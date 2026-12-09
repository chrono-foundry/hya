//! Stage the release package and the source installer's Bun programs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};

const BUN_VERSION: &str = "1.4.2";
const PKG_LOCK: &[&str] = &["package.json", "bun.lock"];
const PKG_TS: &[&str] = &["package.json", "bun.lock", "tsconfig.json"];
const TUI_FILES: &[&str] = &[
    "package.json",
    "bun.lock",
    "bunfig.toml",
    "tsconfig.json",
    "frontend-version.ts",
];
const RUNTIMES: &[(&str, &str, &[&str], &[&str])] = &[
    (
        "crates/hya-plugin-bun/adapter",
        "lib/hya/bun-adapter",
        PKG_LOCK,
        &["src"],
    ),
    (
        "crates/hya-plugin-claude/adapter",
        "lib/hya/claude-adapter",
        PKG_LOCK,
        &["src"],
    ),
    ("packages/hya-tui-sdk", "lib/hya/tui-sdk", PKG_TS, &["src"]),
    ("packages/hya-tui", "lib/hya/tui", TUI_FILES, &["src"]),
    (
        "packages/hya-tui-web",
        "lib/hya/tui-web",
        PKG_TS,
        &["src", "web"],
    ),
];

struct StageReleaseArgs {
    bin_dir: PathBuf,
    package_root: PathBuf,
    target: String,
}

fn parse_stage_release_args(args: &[String]) -> Result<Option<StageReleaseArgs>> {
    let usage = "usage: cargo run -p xtask -- stage-release --bin-dir <dir> --package-root <dir> [--target <triple>]";
    if matches!(args, [f] if f == "--help" || f == "-h") {
        println!("{usage}");
        return Ok(None);
    }
    let mut bin_dir = None;
    let mut package_root = None;
    let mut target = None;
    let mut i = 0;
    while i < args.len() {
        let Some(val) = args.get(i + 1) else {
            bail!("{usage}");
        };
        match args[i].as_str() {
            "--bin-dir" => bin_dir = Some(PathBuf::from(val)),
            "--package-root" => package_root = Some(PathBuf::from(val)),
            "--target" => target = Some(val.clone()),
            _ => bail!("{usage}"),
        }
        i += 2;
    }
    let (Some(bin_dir), Some(package_root)) = (bin_dir, package_root) else {
        bail!("{usage}");
    };
    Ok(Some(StageReleaseArgs {
        bin_dir,
        package_root,
        target: target.unwrap_or_else(|| host_target().to_owned()),
    }))
}

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let Some(opts) = parse_stage_release_args(&args)? else {
        return Ok(());
    };
    let _ = opentui_native_pkg(&opts.target)?;
    let bun = bun_on_path()?.canonicalize()?;
    let ver = crate::run_cmd(Command::new(&bun).arg("--version"), "bun --version")?;
    ensure!(
        String::from_utf8_lossy(&ver).trim() == BUN_VERSION,
        "Bun from PATH must report version {BUN_VERSION}"
    );

    let (root, pkg) = (crate::root(), opts.package_root.as_path());
    stage_binaries(&opts.bin_dir, pkg)?;
    for f in ["README.md", "THIRD_PARTY_NOTICES"] {
        crate::copy_file(&root.join(f), &pkg.join(f))?;
    }

    // Pinned Bun 1.4.2 and `@opentui/core-<target>@0.5.12` (`libopentui`) are
    // provisioned by scripts/hya-install.sh (and reused by `hya update`)
    // rather than embedded in every release archive. The archive carries the
    // pins, since `hya update` runs the installer of the release it replaces.
    stage_bun_programs(&root, pkg, &bun)?;
    crate::write_file(
        &pkg.join("lib/hya/runtime-pins.sh"),
        runtime_pins(&fs::read_to_string(root.join("scripts/hya-install.sh"))?)?,
    )?;

    let tui = pkg.join("lib/hya/tui");
    crate::copy_file(
        &root.join("packages/hya-tui/build.ts"),
        &tui.join("build.ts"),
    )?;
    crate::run_status(
        Command::new(&bun).args(["run", "build"]).current_dir(&tui),
        "bun build (hya-tui)",
    )?;
    prune_tui(&tui)?;

    let tui_web = pkg.join("lib/hya/tui-web");
    crate::copy_file(
        &root.join("packages/hya-tui-web/build.ts"),
        &tui_web.join("build.ts"),
    )?;
    crate::run_status(
        Command::new(&bun)
            .args(["run", "build"])
            .current_dir(&tui_web),
        "bun build (hya-tui-web)",
    )?;
    prune_tui_web(&tui_web)?;

    prune_tui_sdk(&pkg.join("lib/hya/tui-sdk"))?;
    prune_adapter(&pkg.join("lib/hya/bun-adapter"), &bun)?;
    prune_adapter(&pkg.join("lib/hya/claude-adapter"), &bun)?;
    Ok(())
}

pub(crate) fn run_bun_programs(args: Vec<String>) -> Result<()> {
    let u = "usage: cargo run -p xtask -- stage-bun-programs --package-root <dir>";
    match args.as_slice() {
        [f] if f == "--help" || f == "-h" => {
            println!("{u}");
            Ok(())
        }
        [f, pkg] if f == "--package-root" => stage_bun_programs(
            &crate::root(),
            Path::new(pkg),
            &bun_on_path()?.canonicalize()?,
        ),
        _ => bail!("{u}"),
    }
}

fn host_target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        _ => "unknown",
    }
}

fn opentui_native_pkg(target: &str) -> Result<(&'static str, &'static str)> {
    match target {
        "x86_64-unknown-linux-gnu" => Ok(("@opentui/core-linux-x64", "libopentui.so")),
        "aarch64-unknown-linux-gnu" => Ok(("@opentui/core-linux-arm64", "libopentui.so")),
        "aarch64-apple-darwin" => Ok(("@opentui/core-darwin-arm64", "libopentui.dylib")),
        "x86_64-apple-darwin" => Ok(("@opentui/core-darwin-x64", "libopentui.dylib")),
        other => bail!("unsupported release target '{other}' for OpenTUI native library"),
    }
}

/// The `# BEGIN runtime pins` … `# END runtime pins` block of the installer.
fn runtime_pins(installer: &str) -> Result<&str> {
    const END: &str = "# END runtime pins\n";
    let begin = installer
        .find("# BEGIN runtime pins")
        .context("scripts/hya-install.sh has no `# BEGIN runtime pins` line")?;
    let len = installer[begin..]
        .find(END)
        .context("scripts/hya-install.sh has no `# END runtime pins` line")?;
    Ok(&installer[begin..begin + len + END.len()])
}

fn stage_binaries(binaries: &Path, package: &Path) -> Result<()> {
    let backend = package.join("bin/hya");
    crate::copy_file(&binaries.join("hya"), &backend)?;
    set_executable(&backend)
}

fn stage_bun_programs(root: &Path, package: &Path, bun: &Path) -> Result<()> {
    for &(src_rel, dst_rel, files, dirs) in RUNTIMES {
        let (src, dst) = (root.join(src_rel), package.join(dst_rel));
        for f in files {
            crate::copy_file(&src.join(f), &dst.join(f))?;
        }
        for d in dirs {
            crate::copy_tree(&src.join(d), &dst.join(d), true)?;
        }
        if files.contains(&"bun.lock") {
            let mut cmd = Command::new(bun);
            cmd.args(["install", "--frozen-lockfile", "--production"])
                .current_dir(&dst);
            crate::run_status(&mut cmd, "bun install")?;
        }
    }
    crate::copy_tree(
        &root.join("proto/hya/v2"),
        &package.join("lib/hya/tui/proto/hya/v2"),
        true,
    )
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => {
            fs::remove_dir_all(path).with_context(|| format!("remove dir {}", path.display()))
        }
        Ok(_) => fs::remove_file(path).with_context(|| format!("remove file {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn prune_tui(tui: &Path) -> Result<()> {
    for req in ["dist/app.js", "dist/run.js", "dist/grpc_client.js"] {
        ensure!(
            tui.join(req).is_file(),
            "missing built TUI artifact {}",
            tui.join(req).display()
        );
    }
    ensure!(
        tui.join("dist/proto/hya/v2").is_dir(),
        "missing built TUI proto directory"
    );

    // Keep only the runtime entry shim (`src/main.ts` + `src/reload.ts`) and
    // the macOS/fallback OS-sandbox helper (`src/extensions/confine.ts`);
    // everything else is already bundled into `dist/{app,run,grpc_client}.js`.
    let kept_src = tui.join(".src.keep");
    remove_if_exists(&kept_src)?;
    for rel in ["src/main.ts", "src/reload.ts", "src/extensions/confine.ts"] {
        crate::copy_file(&tui.join(rel), &kept_src.join(rel))?;
    }
    remove_if_exists(&tui.join("src"))?;
    fs::rename(kept_src.join("src"), tui.join("src"))?;
    remove_if_exists(&kept_src)?;

    // `node_modules` (including `@opentui/core-<target>/libopentui.{so,dylib}`)
    // is omitted from the release archive and provisioned by hya-install.sh.
    for dead in [
        "node_modules",
        "proto",
        "build.ts",
        "bun.lock",
        "bunfig.toml",
        "tsconfig.json",
    ] {
        remove_if_exists(&tui.join(dead))?;
    }
    Ok(())
}

fn prune_tui_web(tui_web: &Path) -> Result<()> {
    ensure!(
        tui_web.join("dist/web/index.html").is_file(),
        "missing prebuilt hya-tui-web bundle {}",
        tui_web.join("dist/web/index.html").display()
    );
    for dead in [
        "node_modules",
        "web",
        "build.ts",
        "bun.lock",
        "tsconfig.json",
    ] {
        remove_if_exists(&tui_web.join(dead))?;
    }
    Ok(())
}

fn prune_tui_sdk(tui_sdk: &Path) -> Result<()> {
    for dead in ["bun.lock", "tsconfig.json", "node_modules/.cache"] {
        remove_if_exists(&tui_sdk.join(dead))?;
    }
    let nm = tui_sdk.join("node_modules");
    if nm.is_dir() {
        prune_tui_sdk_node_modules(&nm)?;
    }
    ensure!(
        nm.join("@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm")
            .is_file(),
        "QuickJS WASM binary missing after tui-sdk pruning"
    );
    Ok(())
}

fn prune_tui_sdk_node_modules(dir: &Path) -> Result<()> {
    for path in crate::sorted_entries(dir)? {
        let meta = fs::symlink_metadata(&path)?;
        if meta.is_dir() {
            prune_tui_sdk_node_modules(&path)?;
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let in_dist = path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "dist");
        let drop = name.ends_with(".map")
            || name.ends_with(".d.ts")
            || name.ends_with(".d.mts")
            || name.ends_with(".browser.mjs")
            || name.ends_with(".cloudflare.cjs")
            || name.ends_with(".cjs")
            || name == "README.md"
            || name == "README.template.md"
            || (in_dist && (name == "index.js" || name == "ffi.js"));
        if drop {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn prune_adapter(adapter: &Path, bun: &Path) -> Result<()> {
    let bundled = adapter.join(".main.bundled.js");
    remove_if_exists(&bundled)?;
    crate::run_status(
        Command::new(bun)
            .args([
                "build",
                "--target=bun",
                "--minify",
                "src/main.ts",
                "--outfile",
                ".main.bundled.js",
            ])
            .current_dir(adapter),
        "bun build (adapter)",
    )?;
    ensure!(
        bundled.is_file(),
        "missing bundled adapter output {}",
        bundled.display()
    );
    let src_dir = adapter.join("src");
    remove_if_exists(&src_dir)?;
    fs::create_dir_all(&src_dir)?;
    fs::rename(&bundled, src_dir.join("main.ts"))?;
    for dead in ["bun.lock", "node_modules"] {
        remove_if_exists(&adapter.join(dead))?;
    }
    Ok(())
}

fn bun_on_path() -> Result<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH").context("PATH is not set")?)
        .map(|d| d.join("bun"))
        .find(|p| p.is_file())
        .context("bun is not on PATH")
}

fn set_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut p = fs::metadata(path)?.permissions();
        p.set_mode(0o755);
        fs::set_permissions(path, p)?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn restaging_binaries_replaces_hya() {
        let dir = tempfile::tempdir().unwrap();
        let (bins, pkg) = (dir.path().join("binaries"), dir.path().join("package"));
        fs::create_dir(&bins).unwrap();
        for build in ["first", "second"] {
            fs::write(bins.join("hya"), build).unwrap();
            stage_binaries(&bins, &pkg).unwrap();
            assert_eq!(fs::read_to_string(pkg.join("bin/hya")).unwrap(), build);
        }
    }

    #[test]
    fn runtime_pins_hold_the_installer_pins() {
        let pins = runtime_pins(include_str!("../../../scripts/hya-install.sh")).unwrap();
        for def in [
            "bun_version=",
            "opentui_version=",
            "bun_asset_for_target()",
            "opentui_asset_for_target()",
        ] {
            assert!(pins.contains(def), "{def} missing from:\n{pins}");
        }
    }

    #[test]
    fn parses_stage_release_target_flag() {
        let args: Vec<String> = [
            "--bin-dir",
            "bins",
            "--package-root",
            "pkg",
            "--target",
            "aarch64-apple-darwin",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let opts = parse_stage_release_args(&args).unwrap().unwrap();
        assert_eq!(opts.bin_dir, PathBuf::from("bins"));
        assert_eq!(opts.package_root, PathBuf::from("pkg"));
        assert_eq!(opts.target, "aarch64-apple-darwin");
        assert_eq!(
            opentui_native_pkg(&opts.target).unwrap(),
            ("@opentui/core-darwin-arm64", "libopentui.dylib")
        );
    }

    #[test]
    fn prunes_tui_drops_node_modules_and_keeps_runtime_entries() {
        let dir = tempfile::tempdir().unwrap();
        let tui = dir.path();
        for f in [
            "package.json",
            "frontend-version.ts",
            "build.ts",
            "bun.lock",
            "bunfig.toml",
            "tsconfig.json",
            "proto/hya/v2/events.proto",
            "dist/app.js",
            "dist/run.js",
            "dist/grpc_client.js",
            "dist/proto/hya/v2/events.proto",
            "src/main.ts",
            "src/reload.ts",
            "src/extensions/confine.ts",
            "src/app/run.tsx",
            "node_modules/@opentui/core-linux-x64/libopentui.so",
            "node_modules/@opentui/core-linux-x64/package.json",
            "node_modules/typescript/lib/typescript.js",
            "node_modules/.cache/dup",
        ] {
            crate::write_file(&tui.join(f), "x").unwrap();
        }
        prune_tui(tui).unwrap();

        for kept in [
            "package.json",
            "frontend-version.ts",
            "dist/app.js",
            "dist/run.js",
            "dist/grpc_client.js",
            "dist/proto/hya/v2/events.proto",
            "src/main.ts",
            "src/reload.ts",
            "src/extensions/confine.ts",
        ] {
            assert!(tui.join(kept).is_file(), "expected kept file {kept}");
        }
        for gone in [
            "build.ts",
            "bun.lock",
            "bunfig.toml",
            "tsconfig.json",
            "proto",
            "src/app",
            "node_modules",
        ] {
            assert!(!tui.join(gone).exists(), "expected pruned path {gone}");
        }
    }

    #[test]
    fn prunes_tui_web_and_tui_sdk_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let web = dir.path().join("tui-web");
        for f in [
            "package.json",
            "bun.lock",
            "tsconfig.json",
            "build.ts",
            "src/main.ts",
            "src/protocol.ts",
            "web/index.html",
            "dist/web/index.html",
            "dist/web/chunk-abc.js",
            "node_modules/@xterm/xterm/lib/xterm.js",
        ] {
            crate::write_file(&web.join(f), "x").unwrap();
        }
        prune_tui_web(&web).unwrap();
        assert!(web.join("dist/web/index.html").is_file());
        assert!(web.join("src/main.ts").is_file());
        assert!(!web.join("node_modules").exists());
        assert!(!web.join("web").exists());

        let sdk = dir.path().join("tui-sdk");
        for f in [
            "package.json",
            "bun.lock",
            "tsconfig.json",
            "src/main.ts",
            "node_modules/.cache/dup",
            "node_modules/quickjs-emscripten-core/package.json",
            "node_modules/quickjs-emscripten-core/README.md",
            "node_modules/quickjs-emscripten-core/dist/index.mjs",
            "node_modules/quickjs-emscripten-core/dist/index.mjs.map",
            "node_modules/quickjs-emscripten-core/dist/index.js",
            "node_modules/quickjs-emscripten-core/dist/index.d.ts",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.mjs",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.cjs",
            "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.browser.mjs",
        ] {
            crate::write_file(&sdk.join(f), "x").unwrap();
        }
        prune_tui_sdk(&sdk).unwrap();
        assert!(
            sdk.join("node_modules/quickjs-emscripten-core/dist/index.mjs")
                .is_file()
        );
        assert!(
            sdk.join(
                "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.wasm"
            )
            .is_file()
        );
        assert!(!sdk.join("node_modules/.cache").exists());
        assert!(
            !sdk.join("node_modules/quickjs-emscripten-core/dist/index.js")
                .exists()
        );
        assert!(
            !sdk.join("node_modules/quickjs-emscripten-core/dist/index.mjs.map")
                .exists()
        );
        assert!(
            !sdk.join(
                "node_modules/@jitl/quickjs-wasmfile-release-sync/dist/emscripten-module.cjs"
            )
            .exists()
        );
    }
}
