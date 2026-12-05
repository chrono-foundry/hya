//! Stage the release package and the source installer's Bun programs.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, bail, ensure};

const BUN_VERSION: &str = "1.4.2";
const PACKAGED_BUN: &str = "lib/hya/bin/bun";

struct BunRuntime {
    source: &'static str,
    destination: &'static str,
    files: &'static [&'static str],
    directories: &'static [&'static str],
}

const PACKAGED_RUNTIMES: &[BunRuntime] = &[
    BunRuntime {
        source: "crates/hya-plugin-bun/adapter",
        destination: "lib/hya/bun-adapter",
        files: &["package.json", "bun.lock"],
        directories: &["src"],
    },
    BunRuntime {
        source: "crates/hya-plugin-claude/adapter",
        destination: "lib/hya/claude-adapter",
        files: &["package.json", "bun.lock"],
        directories: &["src"],
    },
    BunRuntime {
        source: "packages/hya-tui-sdk",
        destination: "lib/hya/tui-sdk",
        files: &["package.json", "bun.lock", "tsconfig.json"],
        directories: &["src"],
    },
    BunRuntime {
        source: "packages/hya-tui",
        destination: "lib/hya/tui",
        files: &[
            "package.json",
            "bun.lock",
            "bunfig.toml",
            "tsconfig.json",
            "frontend-version.ts",
        ],
        directories: &["src"],
    },
    BunRuntime {
        source: "packages/hya-tui-web",
        destination: "lib/hya/tui-web",
        files: &["package.json", "bun.lock", "tsconfig.json"],
        directories: &["src", "web"],
    },
];

pub(crate) fn run(args: Vec<String>) -> Result<()> {
    let usage = "usage: cargo run -p xtask -- stage-release --bin-dir <dir> --package-root <dir>";
    match args.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{usage}");
            Ok(())
        }
        [a, bins, b, pkg] if a == "--bin-dir" && b == "--package-root" => {
            let bun = bun_on_path()?;
            let ver = Command::new(&bun).arg("--version").output()?;
            ensure!(
                ver.status.success() && String::from_utf8_lossy(&ver.stdout).trim() == BUN_VERSION,
                "Bun from PATH must report version {BUN_VERSION}"
            );
            stage(
                &crate::root(),
                Path::new(bins),
                Path::new(pkg),
                &bun.canonicalize()?,
            )
        }
        _ => bail!("{usage}"),
    }
}

pub(crate) fn run_bun_programs(args: Vec<String>) -> Result<()> {
    let usage = "usage: cargo run -p xtask -- stage-bun-programs --package-root <dir>";
    match args.as_slice() {
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{usage}");
            Ok(())
        }
        [flag, pkg] if flag == "--package-root" => stage_bun_programs(
            &crate::root(),
            Path::new(pkg),
            &bun_on_path()?.canonicalize()?,
        ),
        _ => bail!("{usage}"),
    }
}

fn stage(root: &Path, binaries: &Path, package: &Path, bun: &Path) -> Result<()> {
    stage_binaries(binaries, package)?;
    for file in ["README.md", "THIRD_PARTY_NOTICES"] {
        copy_file(&root.join(file), &package.join(file))?;
    }
    let packaged_bun = package.join(PACKAGED_BUN);
    copy_file(bun, &packaged_bun)?;
    set_executable(&packaged_bun)?;
    let packaged_bun = packaged_bun.canonicalize()?;
    stage_bun_programs(root, package, &packaged_bun)?;
    let tui = package.join("lib/hya/tui");
    copy_file(
        &root.join("packages/hya-tui/build.ts"),
        &tui.join("build.ts"),
    )?;
    run_bun(&packaged_bun, &tui, &["run", "build"])
}

fn stage_binaries(binaries: &Path, package: &Path) -> Result<()> {
    let backend = package.join("bin/hya");
    copy_file(&binaries.join("hya"), &backend)?;
    set_executable(&backend)
}

fn stage_bun_programs(root: &Path, package: &Path, bun: &Path) -> Result<()> {
    for rt in PACKAGED_RUNTIMES {
        let (src, dst) = (root.join(rt.source), package.join(rt.destination));
        for f in rt.files {
            copy_file(&src.join(f), &dst.join(f))?;
        }
        for d in rt.directories {
            copy_dir(&src.join(d), &dst.join(d))?;
        }
        if rt.files.contains(&"bun.lock") {
            run_bun(bun, &dst, &["install", "--frozen-lockfile", "--production"])?;
        }
    }
    Ok(())
}

fn run_bun(bun: &Path, dir: &Path, args: &[&str]) -> Result<()> {
    let status = Command::new(bun)
        .args(args)
        .current_dir(dir)
        .status()
        .with_context(|| format!("run Bun in {}", dir.display()))?;
    ensure!(
        status.success(),
        "Bun {args:?} failed in {}: {status}",
        dir.display()
    );
    Ok(())
}

fn bun_on_path() -> Result<PathBuf> {
    let path = std::env::var_os("PATH").context("PATH is not set")?;
    std::env::split_paths(&path)
        .map(|d| d.join("bun"))
        .find(|p| p.is_file())
        .context("bun is not on PATH")
}

fn copy_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(p) = dst.parent() {
        fs::create_dir_all(p)?;
    }
    fs::copy(src, dst).with_context(|| format!("copy {} to {}", src.display(), dst.display()))?;
    Ok(())
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let (sp, dp) = (entry.path(), dst.join(entry.file_name()));
        let meta = fs::symlink_metadata(&sp)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "release source contains symlink {}",
            sp.display()
        );
        if meta.is_dir() {
            copy_dir(&sp, &dp)?;
        } else if meta.is_file() {
            copy_file(&sp, &dp)?;
        } else {
            bail!("release source contains unsupported path {}", sp.display());
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms)?;
    Ok(())
}
#[cfg(not(unix))]
fn set_executable(_path: &Path) -> Result<()> {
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
