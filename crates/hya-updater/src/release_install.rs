//! Bare `hya update`: reinstall the running prefix from the published GitHub
//! releases with the same installer `curl … | sh` runs.
//!
//! It trusts HTTPS to the release host and each release's `SHA256SUMS`
//! (docs/getting-started/installation.md).
use clap::Args;
use std::fs;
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
    /// Registry name or file mirror used to find native ABI replacements.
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

/// Content changes installed by a successful release installation.
#[derive(Debug)]
pub struct InstalledChanges {
    /// Installed backend path, used to start the new daemon image.
    pub executable: PathBuf,
    /// Whether `bin/hya` contents changed.
    pub binary_changed: bool,
    /// Whether the installed bundle tree changed.
    pub bundles_changed: bool,
}

/// Run the embedded installer and compare installed backend and bundle contents.
pub fn run_release_install(args: &ReleaseInstallArgs) -> Result<InstalledChanges, String> {
    let staged = run_release_install_with_rollback(args)?;
    staged.commit()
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

const TREES: [&str; 3] = ["bin", "lib/hya", "bundles"];

/// An installed release with the previous prefix retained until ABI sync succeeds.
pub struct StagedInstall {
    /// Files changed by the installer.
    pub changes: InstalledChanges,
    backup: PrefixBackup,
}

impl StagedInstall {
    /// Keep the installed release and discard the saved prefix.
    ///
    /// # Errors
    /// The saved copy cannot be removed. The installed release remains committed.
    pub fn commit(mut self) -> Result<InstalledChanges, String> {
        self.backup.armed = false;
        self.backup.remove()?;
        Ok(self.changes)
    }

    /// Restore the original prefix.
    ///
    /// # Errors
    /// A restore rename or backup cleanup fails.
    pub fn rollback(mut self) -> Result<(), String> {
        self.backup.rollback()
    }
}

struct PrefixBackup {
    prefix: PathBuf,
    dir: PathBuf,
    present: Vec<&'static str>,
    armed: bool,
}

impl PrefixBackup {
    fn new(prefix: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&prefix)
            .map_err(|error| format!("create {}: {error}", prefix.display()))?;
        let prefix = prefix
            .canonicalize()
            .map_err(|error| format!("resolve {}: {error}", prefix.display()))?;
        let dir = prefix.join(".hya-update-backup");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(&dir).map_err(|error| {
            format!(
                "create {}: {error}; check for another update or a retained backup",
                dir.display()
            )
        })?;
        let mut backup = Self {
            prefix,
            dir,
            present: Vec::new(),
            armed: false,
        };
        if let Err(error) = backup.snapshot() {
            return match backup.remove() {
                Ok(()) => Err(error),
                Err(cleanup) => Err(format!("{error}; {cleanup}")),
            };
        }
        backup.armed = true;
        Ok(backup)
    }

    fn snapshot(&mut self) -> Result<(), String> {
        for (index, tree) in TREES.into_iter().enumerate() {
            let path = self.prefix.join(tree);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => return Err(format!("expected a directory at {}", path.display())),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(format!("inspect {}: {error}", path.display())),
            }
            let status = Command::new("cp")
                .arg("-a")
                .arg(&path)
                .arg(self.dir.join(format!("original-{index}")))
                .status()
                .map_err(|error| format!("back up {}: {error}", path.display()))?;
            if !status.success() {
                return Err(format!("back up {}: cp failed ({status})", path.display()));
            }
            self.present.push(tree);
        }
        Ok(())
    }

    fn remove(&self) -> Result<(), String> {
        fs::remove_dir_all(&self.dir)
            .map_err(|error| format!("remove backup {}: {error}", self.dir.display()))
    }

    fn rollback(&mut self) -> Result<(), String> {
        self.armed = false;
        let mut errors = Vec::new();
        for (index, tree) in TREES.into_iter().enumerate() {
            let path = self.prefix.join(tree);
            let rejected = self.dir.join(format!("rejected-{index}"));
            let moved = match fs::rename(&path, &rejected) {
                Ok(()) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => {
                    errors.push(format!("move {} aside: {error}", path.display()));
                    continue;
                }
            };
            if self.present.contains(&tree)
                && let Err(error) = fs::rename(self.dir.join(format!("original-{index}")), &path)
            {
                errors.push(format!("restore {}: {error}", path.display()));
                if moved && let Err(error) = fs::rename(&rejected, &path) {
                    errors.push(format!("restore rejected {}: {error}", path.display()));
                }
            }
        }
        if errors.is_empty() {
            self.remove()
        } else {
            Err(format!(
                "{}; backup retained at {}",
                errors.join("; "),
                self.dir.display()
            ))
        }
    }
}

impl Drop for PrefixBackup {
    fn drop(&mut self) {
        if self.armed
            && let Err(error) = self.rollback()
        {
            eprintln!("hya update: {error}");
        }
    }
}

/// Run the release installer and retain a rollback copy of the prefix.
///
/// # Errors
/// The installed prefix cannot be backed up, installed, or restored.
pub fn run_release_install_with_rollback(
    args: &ReleaseInstallArgs,
) -> Result<StagedInstall, String> {
    let mut backup = PrefixBackup::new(install_prefix(args)?)?;
    match install_release(args, &backup.prefix) {
        Ok(changes) => Ok(StagedInstall { changes, backup }),
        Err(error) => match backup.rollback() {
            Ok(()) => Err(error),
            Err(rollback) => Err(format!("{error}; rollback failed: {rollback}")),
        },
    }
}

fn install_release(args: &ReleaseInstallArgs, prefix: &Path) -> Result<InstalledChanges, String> {
    let executable = prefix.join("bin/hya");
    let binary_before = fingerprint(&executable)?;
    let bundles_before = fingerprint(&prefix.join("bundles"))?;
    let mut command = Command::new("sh");
    command
        .env("HYA_INSTALL_SKIP_PROFILE", "1")
        .args(["-s", "--", "--prefix"])
        .arg(prefix);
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
    if status.success() {
        Ok(InstalledChanges {
            binary_changed: binary_before != fingerprint(&executable)?,
            bundles_changed: bundles_before != fingerprint(&prefix.join("bundles"))?,
            executable,
        })
    } else {
        Err(format!("the installer failed ({status})"))
    }
}

// Hash sorted paths and file contents, so additions/removals and replacements count.
fn fingerprint(path: &Path) -> Result<Vec<u8>, String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    fn visit(path: &Path, hash: &mut Sha256) -> std::io::Result<()> {
        if path.is_dir() {
            let mut entries = std::fs::read_dir(path)?.collect::<Result<Vec<_>, _>>()?;
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name();
                hash.update(name.as_encoded_bytes().len().to_le_bytes());
                hash.update(name.as_encoded_bytes());
                visit(&entry.path(), hash)?;
            }
        } else {
            let mut file = std::fs::File::open(path)?;
            hash.update(file.metadata()?.len().to_le_bytes());
            let mut buffer = [0; 65536];
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
        }
        Ok(())
    }
    let mut hash = Sha256::new();
    if path.exists() {
        visit(path, &mut hash).map_err(|error| format!("read {}: {error}", path.display()))?;
    }
    Ok(hash.finalize().to_vec())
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
    fn fingerprints_detect_replacements_additions_and_removals() {
        let scratch = Scratch::new("fingerprint");
        let root = scratch.0.join("bundles");
        let missing = super::fingerprint(&root)
            .unwrap_or_else(|error| panic!("fingerprint fixture: {error}"));
        let file = scratch.file("bundles/a.hyabundle");
        fs::write(&file, "first").unwrap_or_else(|error| panic!("fingerprint fixture: {error}"));
        let first = super::fingerprint(&root)
            .unwrap_or_else(|error| panic!("fingerprint fixture: {error}"));
        assert_ne!(missing, first);
        assert_eq!(
            first,
            super::fingerprint(&root)
                .unwrap_or_else(|error| panic!("fingerprint fixture: {error}"))
        );
        fs::write(&file, "other").unwrap_or_else(|error| panic!("fingerprint fixture: {error}"));
        assert_ne!(
            first,
            super::fingerprint(&root)
                .unwrap_or_else(|error| panic!("fingerprint fixture: {error}"))
        );
        fs::remove_file(file).unwrap_or_else(|error| panic!("fingerprint fixture: {error}"));
        assert_eq!(
            missing,
            super::fingerprint(&root)
                .unwrap_or_else(|error| panic!("fingerprint fixture: {error}"))
        );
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
