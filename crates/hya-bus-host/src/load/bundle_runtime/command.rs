//! The command line of a bundle process.
use std::path::Path;

use crate::CoreError;
use crate::bundle::{PreparedProcessExtension, PreparedProcessKind};
use crate::load::plugins;
use crate::plugin::messages::PluginKindWire;

pub(super) fn expand_vars(v: &str, root: &Path, cfg_file: &Path, cfg_dir: &Path) -> String {
    let r = root.to_string_lossy();
    v.replace("${BUNDLE_ROOT}", &r)
        .replace("${CLAUDE_PLUGIN_ROOT}", &r)
        .replace("${BUNDLE_CONFIG_DIR}", &cfg_dir.to_string_lossy())
        .replace("${BUNDLE_CONFIG_FILE}", &cfg_file.to_string_lossy())
}
pub(super) fn argv_vars(
    cmd: &[String],
    root: &Path,
    cfg_file: &Path,
    cfg_dir: &Path,
) -> Vec<String> {
    cmd.iter()
        .map(|a| {
            let exp = expand_vars(a, root, cfg_file, cfg_dir);
            let p = Path::new(&exp);
            if p.is_relative() && root.join(p).is_file() {
                root.join(p).to_string_lossy().into_owned()
            } else {
                exp
            }
        })
        .collect()
}
pub fn resolve_process_command(
    namespace: &str,
    proc: &PreparedProcessExtension,
    root: &Path,
    cfg_file: &Path,
    cfg_dir: &Path,
) -> Result<(Vec<String>, PluginKindWire), CoreError> {
    let mut cmd = argv_vars(&proc.command, root, cfg_file, cfg_dir);
    let kind = match proc.kind {
        PreparedProcessKind::Rust => PluginKindWire::Rust,
        PreparedProcessKind::Bun => {
            if cmd.first().is_some_and(|p| p == "bun")
                && let Some(bun) = plugins::find_bun()
            {
                cmd[0] = bun.to_string_lossy().into_owned();
            }
            PluginKindWire::Bun
        }
        PreparedProcessKind::Claude => {
            let bun = plugins::find_bun()
                .ok_or_else(|| CoreError::Invalid("Claude bundle requires Bun".into()))?;
            let adapter = plugins::claude_adapter_dir().join("src/main.ts");
            let mut runner = vec![
                bun.to_string_lossy().into_owned(),
                "run".into(),
                adapter.to_string_lossy().into_owned(),
                "--plugin-id".into(),
                namespace.into(),
            ];
            runner.append(&mut cmd);
            cmd = runner;
            PluginKindWire::Claude
        }
    };
    Ok((cmd, kind))
}
