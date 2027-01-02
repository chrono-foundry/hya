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
    // Windows has no `cc`: build the DLL with clang and export the entry
    // point through a .def file (MSVC semantics export nothing by default).
    if cfg!(windows) && !sanitize {
        let def = dir.join("fixture.def");
        std::fs::write(dir.join("pthread.h"), include_str!("pthread_shim.h")).unwrap();
        let find_tool = |name: &str, known: &str| -> Option<String> {
            [name, known].into_iter().find_map(|c| {
                std::process::Command::new(c)
                    .arg("--version")
                    .output()
                    .is_ok_and(|o| o.status.success())
                    .then(|| c.to_owned())
            })
        };
        let clang = find_tool("clang", r"C:\Program Files\LLVM\bin\clang.exe")
            .expect("clang is required to build the v3 fixture DLL on Windows");
        let nm = find_tool("llvm-nm", r"C:\Program Files\LLVM\bin\llvm-nm.exe")
            .expect("llvm-nm is required to build the v3 fixture DLL on Windows");
        // MSVC semantics export nothing by default: export exactly the
        // symbols this mode defines (the entry point, plus test helpers
        // like `late_release` when the mode includes them).
        let obj = dir.join("fixture.obj");
        let compiled = std::process::Command::new(&clang)
            .args(["-std=c11", "-c", &format!("-DMODE={mode}")])
            .arg(format!("-I{}", dir.display()))
            .arg(&source)
            .arg("-o")
            .arg(&obj)
            .output()
            .unwrap();
        assert!(
            compiled.status.success(),
            "{}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        let symbols = std::process::Command::new(&nm)
            .arg(&obj)
            .output()
            .unwrap();
        let defined = |name: &str| {
            String::from_utf8_lossy(&symbols.stdout)
                .lines()
                .any(|l| l.ends_with(name) && l.contains(" T "))
        };
        let mut def_text = String::from("EXPORTS\n    hya_v3_entry\n");
        if defined("late_release") {
            def_text.push_str("    late_release\n");
        }
        std::fs::write(&def, def_text).unwrap();
        let output = std::process::Command::new(&clang)
            .args(["-shared"])
            .arg(&obj)
            .arg(format!("-Wl,/DEF:{}", def.display()))
            .arg("-o")
            .arg(&library)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return std::fs::read(library).unwrap();
    }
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
