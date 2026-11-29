//! `hya bundle install --claude`: translating a Claude Code plugin source
//! into a staged `.hyabundle` package through the bundled Claude adapter.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context as _;

use crate::write_public_package;

/// Translate a local Claude Code plugin directory or marketplace reference into a staged
/// `.hyabundle` package via the bundled Claude adapter.
///
/// The adapter prints one JSON envelope (`hya-plugin-claude::emit`) with the
/// standard `Plugin`/`Bundle` manifest and its translated files; they are prepared through
/// the canonical `hya_bundle` pipeline, so namespace and digest validation is
/// shared with every other install path.
pub(super) async fn stage_claude_source(source: &Path) -> anyhow::Result<PathBuf> {
    let source_text = source.to_string_lossy();
    let marketplace = if source.is_dir() {
        None
    } else {
        source_text
            .rsplit_once('#')
            .filter(|(root, entry)| !root.is_empty() && !entry.is_empty())
    };
    anyhow::ensure!(
        source.is_dir() || marketplace.is_some(),
        "--claude source must be a local plugin directory or <marketplace-root>#<entry>: {}",
        source.display()
    );
    let Some(bun) = hya_app::plugins::find_bun() else {
        anyhow::bail!(
            "BUN_REQUIRED: installing `{}` needs Bun on PATH (or `BUN`) to run the Claude adapter",
            source.display()
        );
    };
    let adapter_main = hya_app::plugins::claude_adapter_dir().join("src/main.ts");
    anyhow::ensure!(
        adapter_main.is_file(),
        "claude adapter not found at {} (set HYA_CLAUDE_ADAPTER_DIR)",
        adapter_main.display()
    );
    let mut command = tokio::process::Command::new(&bun);
    command
        .arg("run")
        .arg(&adapter_main)
        .arg("--emit-bundle-manifest");
    if let Some((root, entry)) = marketplace {
        command
            .arg("--marketplace")
            .arg(root)
            .arg("--entry")
            .arg(entry);
    } else {
        command.arg("--plugin-dir").arg(source);
    }
    let output = command
        .output()
        .await
        .with_context(|| format!("run Claude adapter for {}", source.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!(
            "claude adapter failed for {} ({}): {}",
            source.display(),
            output.status,
            stderr.trim()
        );
    }
    let emit =
        hya_plugin_claude::emit::parse_manifest_emit(&String::from_utf8_lossy(&output.stdout))
            .map_err(|error| anyhow::anyhow!("parse claude adapter manifest envelope: {error}"))?;
    let mut files = Vec::with_capacity(emit.files.len() + 1);
    files.push(hya_bundle::SourceFile::new(
        "bundle.yaml",
        emit.manifest.clone().into_bytes(),
    ));
    for file in &emit.files {
        files.push(hya_bundle::SourceFile::new(
            file.path.clone(),
            file.content.clone().into_bytes(),
        ));
    }
    let bundle_source = hya_bundle::BundleSource::new(source.display().to_string(), files);
    // `write_public_package` runs the canonical prepare pipeline, so namespace,
    // digest, and identity validation is shared with every other install path.
    let bytes = write_public_package(&bundle_source).context("prepare claude plugin bundle")?;

    let registry_path = hya_app::bundle_registry_path();
    let registry_parent = registry_path
        .parent()
        .context("bundle registry path has no parent")?;
    let staging_root = registry_parent.join("staging");
    fs::create_dir_all(&staging_root)
        .with_context(|| format!("create staging directory {}", staging_root.display()))?;
    let staged = staging_root.join(format!(
        "claude-install-{}.hyabundle",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    ));
    fs::write(&staged, bytes)
        .with_context(|| format!("write staged package {}", staged.display()))?;
    Ok(staged)
}
