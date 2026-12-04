//! Published JSON Schemas for the declarative TOML files.
//!
//! `public/schema/v3/*.json` is the hand-maintained source; `hya config schema`
//! prints those bytes unchanged.

/// The published Draft 2020-12 schema named `kind` (`config`, `models`,
/// `profile`, `tui` or `permissions`).
#[must_use]
pub fn published_schema(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "config" => include_str!("../../../../../public/schema/v3/config.json"),
        "models" => include_str!("../../../../../public/schema/v3/models.json"),
        "profile" => include_str!("../../../../../public/schema/v3/profile.json"),
        "tui" => include_str!("../../../../../public/schema/v3/tui.json"),
        "permissions" => include_str!("../../../../../public/schema/v3/permissions.json"),
        _ => return None,
    })
}

/// Validate the syntax and declared version of an existing TUI configuration.
pub fn validate_tui_file(path: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::{Context as _, ensure};
    if path.try_exists()? {
        let raw =
            std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        let file: toml::Table =
            toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        ensure!(
            file.get("version")
                .is_none_or(|v| v.as_integer() == Some(2)),
            "{} requires version = 2",
            path.display()
        );
    }
    Ok(())
}
