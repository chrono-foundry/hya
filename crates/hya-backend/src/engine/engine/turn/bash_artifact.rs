//! Private Bash output artifacts: a spill the `bash` tool wrote is deleted
//! unless the durable tool result keeps its exact path.

use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

use hya_tool::ToolError;
use serde_json::Value;

use crate::engine::error::CoreError;

/// One validated private Bash artifact held until its durable result publishes.
struct OwnedBashArtifact {
    path: PathBuf,
    output_path: String,
    remove_parent_dir: bool,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

/// Delete a pre-hook Bash spill unless the durable result retains its exact path.
pub(super) struct BashArtifactGuard {
    bash: bool,
    artifact: Option<OwnedBashArtifact>,
    yielded_path: Option<String>,
}

impl BashArtifactGuard {
    /// Capture only a private artifact emitted by the executed Bash tool beneath
    /// the bound workdir's canonical tool-output directory.
    pub(super) fn capture(tool: &str, output: Option<&Value>, workdir: &Path) -> Self {
        let bash = tool == "bash" || tool == "shell";
        let artifact = if bash {
            output.and_then(|output| validated_bash_artifact(output, workdir))
        } else {
            None
        };
        // A yielded job owns its private output through its supervisor. Keep
        // the original path publishable without treating it as a spill to unlink.
        let yielded_path = output
            .filter(|_| bash)
            .and_then(|value| value.get("metadata"))
            .filter(|meta| meta["stillRunning"] == true)
            .and_then(|meta| meta["outputPath"].as_str())
            .map(str::to_owned);
        Self {
            bash,
            artifact,
            yielded_path,
        }
    }

    /// Return whether the post-hook, post-cap result exposes the exact captured path.
    pub(super) fn retained_by(&self, output: &Value) -> bool {
        let Some(artifact) = self.artifact.as_ref() else {
            return false;
        };
        output
            .get("metadata")
            .and_then(|metadata| metadata.get("outputPath"))
            .and_then(Value::as_str)
            == Some(artifact.output_path.as_str())
    }

    /// Remove an output path introduced or changed by a Bash after-hook.
    pub(super) fn remove_unowned_path(&self, output: &mut Value) {
        if !self.bash
            || self.retained_by(output)
            || self.yielded_path.as_ref().is_some_and(|path| {
                output["metadata"]["outputPath"].as_str() == Some(path.as_str())
            })
        {
            return;
        }
        if let Some(Value::Object(metadata)) = output.get_mut("metadata") {
            metadata.remove("outputPath");
        }
    }

    /// Delete the captured artifact after a hook removes or rejects its path.
    ///
    /// # Errors
    /// Returns a contextual core/tool I/O error when identity revalidation or
    /// removal fails. The guard remains armed so unwinding retries cleanup.
    pub(super) fn discard(&mut self) -> Result<(), CoreError> {
        let Some(artifact) = self.artifact.as_ref() else {
            return Ok(());
        };
        match remove_owned_bash_artifact(artifact) {
            Ok(()) => {
                self.artifact = None;
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.artifact = None;
                Ok(())
            }
            Err(error) => Err(ToolError::Io(error).into()),
        }
    }

    /// Disarm cleanup after the durable ToolResult containing the path publishes.
    pub(super) fn disarm(&mut self) {
        self.artifact = None;
    }
}

impl Drop for BashArtifactGuard {
    fn drop(&mut self) {
        if let Some(artifact) = self.artifact.as_ref() {
            let _ = remove_owned_bash_artifact(artifact);
        }
    }
}

/// Validate a pre-hook Bash output path without trusting hook-provided metadata.
///
/// Accepts either:
/// - `crate::core`'s per-call private temp spill `<temp_dir>/hya-bash-XXXXXX/output`
///   inside a `0o700` directory, or
/// - `<workdir>/.hya/tool-output/tool_*.txt` (`0o600`).
fn validated_bash_artifact(output: &Value, workdir: &Path) -> Option<OwnedBashArtifact> {
    let output_path = output
        .get("metadata")?
        .get("outputPath")?
        .as_str()?
        .to_owned();
    let supplied = Path::new(&output_path);
    if !supplied.is_absolute() {
        return None;
    }
    let file_name = supplied.file_name()?.to_str()?;
    let parent_dir = supplied.parent()?;
    let metadata = std::fs::symlink_metadata(supplied).ok()?;
    if !metadata.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    if metadata.nlink() != 1 {
        return None;
    }
    let remove_parent_dir = if file_name == "output"
        && parent_dir
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("hya-bash-"))
    {
        let temp_root = std::fs::canonicalize(std::env::temp_dir()).ok()?;
        let parent_meta = std::fs::symlink_metadata(parent_dir).ok()?;
        if !parent_meta.file_type().is_dir() {
            return None;
        }
        #[cfg(unix)]
        if parent_meta.mode() & 0o077 != 0 {
            return None;
        }
        let grand_parent = std::fs::canonicalize(parent_dir.parent()?).ok()?;
        if grand_parent != temp_root {
            return None;
        }
        true
    } else if file_name.starts_with("tool_") && file_name.ends_with(".txt") {
        let root = std::fs::canonicalize(workdir.join(".hya/tool-output")).ok()?;
        let parent = std::fs::canonicalize(parent_dir).ok()?;
        if parent != root {
            return None;
        }
        #[cfg(unix)]
        if metadata.mode() & 0o077 != 0 {
            return None;
        }
        false
    } else {
        return None;
    };
    Some(OwnedBashArtifact {
        path: supplied.to_path_buf(),
        output_path,
        remove_parent_dir,
        #[cfg(unix)]
        device: metadata.dev(),
        #[cfg(unix)]
        inode: metadata.ino(),
    })
}

/// Revalidate the captured inode immediately before deleting the artifact path.
fn remove_owned_bash_artifact(artifact: &OwnedBashArtifact) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(&artifact.path)?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::other(
            "Bash output artifact is no longer a regular file",
        ));
    }
    #[cfg(unix)]
    if metadata.dev() != artifact.device || metadata.ino() != artifact.inode {
        return Err(io::Error::other(
            "Bash output artifact identity changed before cleanup",
        ));
    }
    std::fs::remove_file(&artifact.path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("remove unpublished Bash output artifact: {error}"),
        )
    })?;
    if artifact.remove_parent_dir
        && let Some(parent) = artifact.path.parent()
    {
        let _ = std::fs::remove_dir(parent);
    }
    Ok(())
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    /// Reject a lexical artifact entry that was swapped to a sibling symlink.
    #[test]
    fn validated_bash_artifact_rejects_symlink_entry() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let workdir = std::env::temp_dir().join(format!(
            "hya-core-bash-artifact-{nonce}-{}",
            std::process::id()
        ));
        let root = workdir.join(".hya/tool-output");
        std::fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"private").unwrap();
        std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o600)).unwrap();
        let supplied = root.join("tool_swapped.txt");
        symlink(&victim, &supplied).unwrap();
        let output = serde_json::json!({
            "metadata": {"outputPath": supplied.to_string_lossy()}
        });

        let artifact = validated_bash_artifact(&output, &workdir);

        assert!(artifact.is_none());
        assert_eq!(std::fs::read(&victim).unwrap(), b"private");
        std::fs::remove_dir_all(workdir).unwrap();
    }
}
