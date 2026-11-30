//! Stage and activate a verified GitHub release with the embedded installer.
//!
//! It trusts HTTPS to the release host and each release's `SHA256SUMS`
//! (docs/getting-started/installation.md).
use clap::Args;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

// Embed the same script served at hya.ed-aisys.com/install.sh.
const INSTALLER_SCRIPT: &str = include_str!("../../../scripts/hya-install.sh");

/// Options of bare `hya update`.
#[derive(Debug, Default, Args)]
pub struct ReleaseInstallArgs {
    /// Install this release instead of the latest stable one
    /// (`0.47.0`, `v0.47.0`, or `v0.47.0-dev.1`).
    #[arg(long, value_name = "VERSION")]
    pub version: Option<String>,
    /// Reinstall even when that version is already installed.
    #[arg(long)]
    pub force: bool,
    /// Install prefix (`<prefix>/bin/hya`); defaults to the running hya's prefix.
    #[arg(long, value_name = "DIR")]
    pub prefix: Option<PathBuf>,
    /// Registry name or direct URL used to find native ABI replacements.
    #[arg(long, value_name = "NAME_OR_URL")]
    pub registry: Option<String>,
    /// Allow pinned source builds when a matching native archive is unavailable.
    #[arg(long)]
    pub from_source: bool,
    /// Confirm building source without a prompt.
    #[arg(short = 'y', long, requires = "from_source")]
    pub yes: bool,
}

// Resolve symlinks before deriving the prefix from the executable path.
fn resolve_install_prefix(executable: &Path) -> Result<PathBuf, String> {
    let real = executable
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", executable.display()))?;
    let bin = real
        .parent()
        .filter(|dir| dir.file_name() == Some("bin".as_ref()));
    match bin.and_then(Path::parent) {
        Some(prefix) if prefix.join("lib/hya").is_dir() => Ok(prefix.to_path_buf()),
        _ => Err(format!(
            "{} is not an installed hya (<prefix>/bin/hya beside <prefix>/lib/hya); \
             pass --prefix to install a release, or rebuild a source checkout",
            real.display()
        )),
    }
}

fn install_prefix(args: &ReleaseInstallArgs) -> Result<PathBuf, String> {
    match &args.prefix {
        Some(prefix) => Ok(prefix.clone()),
        None => {
            let executable = std::env::current_exe()
                .map_err(|error| format!("cannot locate the running hya: {error}"))?;
            resolve_install_prefix(&executable)
        }
    }
}

/// Result of checking and staging a release.
pub enum ReleaseStage {
    /// Both the live executable and installed version already match.
    AlreadyInstalled,
    /// A verified release ready for application preflight.
    Staged(StagedRelease),
}

/// A verified release whose live prefix has not been changed.
pub struct StagedRelease {
    prefix: PathBuf,
    dir: PathBuf,
    _lock: File,
    clean_up: bool,
}

impl StagedRelease {
    /// Executable to use for ABI preflight before activation.
    pub fn staged_executable(&self) -> PathBuf {
        self.dir.join("bin/hya")
    }

    /// Swap the release trees, keeping the original paths available for rollback.
    ///
    /// # Errors
    /// A filesystem operation fails. Completed renames are reversed on error.
    pub fn activate(self) -> Result<ActivatedRelease, String> {
        let mut activated = ActivatedRelease {
            staged: self,
            swaps: Vec::new(),
        };
        if let Err(error) = activated.swap() {
            return match activated.rollback() {
                Ok(()) => Err(error),
                Err(rollback) => Err(format!("{error}; rollback failed: {rollback}")),
            };
        }
        Ok(activated)
    }
}

impl Drop for StagedRelease {
    fn drop(&mut self) {
        if self.clean_up
            && let Err(error) = fs::remove_dir_all(&self.dir)
        {
            eprintln!("hya update: remove {}: {error}", self.dir.display());
        }
    }
}

struct TreeSwap {
    tree: &'static str,
    backed_up: bool,
    activated: bool,
}

/// An activated release with its original prefix trees retained.
pub struct ActivatedRelease {
    staged: StagedRelease,
    swaps: Vec<TreeSwap>,
}

impl ActivatedRelease {
    /// Backend executable in the activated prefix.
    pub fn executable(&self) -> PathBuf {
        self.staged.prefix.join("bin/hya")
    }

    /// Keep the activated release and discard staging and backups.
    ///
    /// # Errors
    /// Cleanup fails. The activated release remains in place.
    pub fn commit(mut self) -> Result<(), String> {
        self.swaps.clear();
        self.clean_up()
    }

    /// Restore the previous release by reversing completed renames.
    ///
    /// # Errors
    /// A rename or cleanup fails. A failed rename preserves the backup.
    pub fn rollback(mut self) -> Result<(), String> {
        self.restore()?;
        self.clean_up()
    }

    fn swap(&mut self) -> Result<(), String> {
        let stage = &self.staged.dir;
        let prefix = &self.staged.prefix;
        // Keep unrelated entries in shared prefixes (for example ~/.local/bin).
        for tree in ["bin", "lib/hya", "bundles"] {
            let live = prefix.join(tree);
            let incoming = stage.join(tree);
            let has_live = match fs::symlink_metadata(&live) {
                Ok(metadata) if metadata.is_dir() => true,
                Ok(_) => return Err(format!("expected a directory at {}", live.display())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(format!("inspect {}: {error}", live.display())),
            };
            if tree == "bundles" && !has_live && !incoming.is_dir() {
                continue;
            }
            create_dir_all(&incoming)?;
            if has_live {
                preserve_other_entries(tree, &live, &incoming)?;
            }
            if tree == "lib/hya" {
                create_dir_all(&prefix.join("lib"))?;
            }
            let backup = stage.join("previous").join(tree);
            if let Some(parent) = backup.parent() {
                create_dir_all(parent)?;
            }
            self.swaps.push(TreeSwap {
                tree,
                backed_up: false,
                activated: false,
            });
            let Some(swap) = self.swaps.last_mut() else {
                unreachable!()
            };
            if has_live {
                rename(&live, &backup)?;
                swap.backed_up = true;
            }
            rename(&incoming, &live)?;
            swap.activated = true;
        }
        Ok(())
    }

    fn restore(&mut self) -> Result<(), String> {
        let dir = &self.staged.dir;
        let mut errors = Vec::new();
        for swap in self.swaps.drain(..).rev() {
            let live = self.staged.prefix.join(swap.tree);
            if swap.activated
                && let Err(error) = rename(&live, &dir.join(swap.tree))
            {
                errors.push(error);
                continue;
            }
            if swap.backed_up
                && let Err(error) = rename(&dir.join("previous").join(swap.tree), &live)
            {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            self.staged.clean_up = false;
            Err(format!(
                "{}; backup retained at {}",
                errors.join("; "),
                dir.display()
            ))
        }
    }

    fn clean_up(&mut self) -> Result<(), String> {
        self.staged.clean_up = false;
        let dir = &self.staged.dir;
        fs::remove_dir_all(dir).map_err(|error| format!("remove {}: {error}", dir.display()))
    }
}

impl Drop for ActivatedRelease {
    fn drop(&mut self) {
        if let Err(error) = self.restore() {
            eprintln!("hya update: {error}");
        }
    }
}

fn preserve_other_entries(tree: &str, live: &Path, incoming: &Path) -> Result<(), String> {
    let entries =
        fs::read_dir(live).map_err(|error| format!("read {}: {error}", live.display()))?;
    for entry in entries {
        let entry = entry.map_err(|error| format!("read {}: {error}", live.display()))?;
        let name = entry.file_name();
        if tree == "bundles"
            && name
                .to_str()
                .is_some_and(|name| name.starts_with("hya-") && name.ends_with(".hyabundle"))
        {
            continue;
        }
        let destination = incoming.join(name);
        match fs::symlink_metadata(&destination) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("inspect {}: {error}", destination.display())),
        }
        let source = entry.path();
        let status = Command::new("cp")
            .arg("-a")
            .arg(&source)
            .arg(&destination)
            .status()
            .map_err(|error| format!("copy {}: {error}", source.display()))?;
        if !status.success() {
            return Err(format!("copy {}: cp failed ({status})", source.display()));
        }
    }
    Ok(())
}

fn create_dir_all(path: &Path) -> Result<(), String> {
    fs::create_dir_all(path).map_err(|error| format!("create {}: {error}", path.display()))
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to)
        .map_err(|error| format!("rename {} to {}: {error}", from.display(), to.display()))
}

/// Stage a checksummed release without swapping any of the live trees.
///
/// # Errors
/// The prefix cannot be locked or the installer fails to stage the release.
pub fn stage_release_install(args: &ReleaseInstallArgs) -> Result<ReleaseStage, String> {
    let prefix = install_prefix(args)?;
    create_dir_all(&prefix)?;
    let prefix = prefix
        .canonicalize()
        .map_err(|error| format!("resolve {}: {error}", prefix.display()))?;
    let lock_path = prefix.join(".hya-update.lock");
    let lock = File::options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| format!("open {}: {error}", lock_path.display()))?;
    lock.try_lock()
        .map_err(|error| format!("lock {}: {error}", lock_path.display()))?;
    let dir = prefix.join(format!(".hya-update-stage.{}", std::process::id()));
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder
        .create(&dir)
        .map_err(|error| format!("create {}: {error}", dir.display()))?;
    let staged = StagedRelease {
        prefix,
        dir,
        _lock: lock,
        clean_up: true,
    };
    stage_with_installer(args, &staged)?;
    if staged.staged_executable().is_file() {
        Ok(ReleaseStage::Staged(staged))
    } else {
        Ok(ReleaseStage::AlreadyInstalled)
    }
}

fn stage_with_installer(args: &ReleaseInstallArgs, staged: &StagedRelease) -> Result<(), String> {
    let mut command = Command::new("sh");
    command
        .env("HYA_INSTALL_SKIP_PROFILE", "1")
        .env("HYA_INSTALL_CURRENT_PREFIX", &staged.prefix)
        .args(["-s", "--", "--prefix"])
        .arg(&staged.dir);
    if let Some(version) = &args.version {
        command.args(["--version", version]);
    }
    if args.force {
        command.arg("--force");
    }
    let mut child = command
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot run sh: {error}"))?;
    let written = child
        .stdin
        .take()
        .ok_or_else(|| "sh has no stdin".to_string())
        .and_then(|mut stdin| {
            stdin
                .write_all(INSTALLER_SCRIPT.as_bytes())
                .map_err(|error| format!("cannot pass the installer to sh: {error}"))
        });
    let status = child
        .wait()
        .map_err(|error| format!("installer did not finish: {error}"))?;
    written?;
    if !status.success() {
        return Err(format!("the installer failed ({status})"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::resolve_install_prefix;
    use std::fs;
    use std::path::PathBuf;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("hya-release-install-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap_or_else(|error| panic!("create scratch: {error}"));
            Self(dir.canonicalize().unwrap_or(dir))
        }

        fn file(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap_or_else(|error| panic!("create dir: {error}"));
            }
            fs::write(&path, "").unwrap_or_else(|error| panic!("write file: {error}"));
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn prefix_is_the_parent_of_bin_holding_lib_hya() {
        let scratch = Scratch::new("installed");
        let exe = scratch.file("prefix/bin/hya");
        fs::create_dir_all(scratch.0.join("prefix/lib/hya")).unwrap_or_default();
        assert_eq!(resolve_install_prefix(&exe), Ok(scratch.0.join("prefix")));
    }

    #[test]
    fn a_build_tree_or_bare_bin_is_not_an_install() {
        let scratch = Scratch::new("build");
        let debug = scratch.file("target/debug/hya");
        let Err(error) = resolve_install_prefix(&debug) else {
            panic!("target/debug accepted as an install");
        };
        assert!(error.contains("--prefix"), "{error}");
        // `bin/hya` without the frontends beside it (e.g. /usr/bin) is refused.
        let bare = scratch.file("usr/bin/hya");
        assert!(resolve_install_prefix(&bare).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_hya_updates_the_prefix_it_points_into() {
        let scratch = Scratch::new("symlink");
        let exe = scratch.file("opt/hya/bin/hya");
        fs::create_dir_all(scratch.0.join("opt/hya/lib/hya")).unwrap_or_default();
        fs::create_dir_all(scratch.0.join("home/bin")).unwrap_or_default();
        let link = scratch.0.join("home/bin/hya");
        std::os::unix::fs::symlink(&exe, &link).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(resolve_install_prefix(&link), Ok(scratch.0.join("opt/hya")));
    }
}
