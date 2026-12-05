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

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let u = "usage: cargo run -p xtask -- stage-release --bin-dir <dir> --package-root <dir>";
    match args.as_slice() {
        [f] if f == "--help" || f == "-h" => {
            println!("{u}");
            Ok(())
        }
        [a, bins, b, pkg] if a == "--bin-dir" && b == "--package-root" => {
            let bun = bun_on_path()?;
            let ver = crate::run_cmd(Command::new(&bun).arg("--version"), "bun --version")?;
            ensure!(
                String::from_utf8_lossy(&ver).trim() == BUN_VERSION,
                "Bun from PATH must report version {BUN_VERSION}"
            );
            let (root, pkg) = (crate::root(), Path::new(pkg));
            stage_binaries(Path::new(bins), pkg)?;
            for f in ["README.md", "THIRD_PARTY_NOTICES"] {
                crate::copy_file(&root.join(f), &pkg.join(f))?;
            }
            let p_bun = pkg.join("lib/hya/bin/bun");
            crate::copy_file(&bun.canonicalize()?, &p_bun)?;
            set_executable(&p_bun)?;
            let p_bun = p_bun.canonicalize()?;
            stage_bun_programs(&root, pkg, &p_bun)?;
            let tui = pkg.join("lib/hya/tui");
            crate::copy_file(
                &root.join("packages/hya-tui/build.ts"),
                &tui.join("build.ts"),
            )?;
            crate::run_status(
                Command::new(&p_bun)
                    .args(["run", "build"])
                    .current_dir(&tui),
                "bun build",
            )
        }
        _ => bail!("{u}"),
    }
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
}
