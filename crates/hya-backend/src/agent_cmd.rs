//! `hya agent list`: the agent catalog of the enabled bundles, without
//! composing a runtime.

use std::io::Write as _;

use anyhow::Context as _;
use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum AgentCommand {
    /// List selectable agents from the active catalog.
    List {
        /// Emit agent list as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub(crate) fn run(
    command: AgentCommand,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<()> {
    match command {
        AgentCommand::List { json } => list(bare, bundles, pure, json),
    }
}

fn list(bare: bool, bundles: Option<&str>, pure: bool, json: bool) -> anyhow::Result<()> {
    let catalog =
        hya_app::builtin_agent_catalog_for(&hya_app::builtin_selection_for(bare, bundles)?)?;
    let mut ordinary = catalog.selectable();
    if pure {
        ordinary.retain(|agent| matches!(agent.origin, hya_engine::AgentOrigin::Builtin));
    }
    ordinary.sort_by(|left, right| left.stable_id.cmp(right.stable_id));

    if json {
        let rows: Vec<serde_json::Value> = ordinary
            .iter()
            .map(|agent| {
                serde_json::json!({
                    "id": agent.stable_id,
                    "mode": agent.selector_mode(),
                    "origin": match agent.origin {
                        hya_engine::AgentOrigin::Builtin => "builtin",
                        hya_engine::AgentOrigin::Bundle { .. } => "bundle",
                    },
                    "description": agent.description,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    let text = list_text(bare, bundles, pure)?;
    let mut out = std::io::stdout().lock();
    if let Err(error) = out.write_all(text.as_bytes()) {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return Ok(());
        }
        return Err(error).context("write agent list");
    }
    Ok(())
}

fn list_text(bare: bool, bundles: Option<&str>, pure: bool) -> anyhow::Result<String> {
    let catalog =
        hya_app::builtin_agent_catalog_for(&hya_app::builtin_selection_for(bare, bundles)?)?;
    let mut ordinary = catalog.selectable();
    if pure {
        ordinary.retain(|agent| matches!(agent.origin, hya_engine::AgentOrigin::Builtin));
    }
    ordinary.sort_by(|left, right| left.stable_id.cmp(right.stable_id));
    let mut text = String::new();
    for agent in ordinary {
        text.push_str(agent.stable_id);
        text.push_str(" (");
        text.push_str(agent.selector_mode());
        text.push(')');
        text.push_str(match agent.origin {
            hya_engine::AgentOrigin::Builtin => " [builtin]\n",
            hya_engine::AgentOrigin::Bundle { .. } => " [bundle]\n",
        });
        if let Some(description) = agent.description.filter(|text| !text.is_empty()) {
            text.push_str("  ");
            text.push_str(description);
            text.push('\n');
        }
    }
    Ok(text)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;

    fn listed_agent_names(text: &str) -> Vec<String> {
        text.lines()
            .filter(|line| !line.starts_with(char::is_whitespace))
            .filter_map(|line| {
                let (name, rest) = line.split_once(" (")?;
                rest.contains(')').then(|| name.to_string())
            })
            .collect()
    }

    #[test]
    fn list_shows_the_catalog_and_never_disk_agents() {
        hya_bundle_tooling::install_source_preparer();
        let text = list_text(false, None, false).unwrap();
        let names = listed_agent_names(&text);
        assert!(names.iter().any(|name| name == "hya-main"), "{text}");
        assert!(names.iter().any(|name| name == "hya-task"), "{text}");
        assert!(!names.iter().any(|name| name == "hya-title"), "{text}");
    }
}
