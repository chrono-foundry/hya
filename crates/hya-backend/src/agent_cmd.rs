//! `hya agent list`: the agent catalog of the selected installed bundles,
//! without composing a runtime.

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

pub(crate) async fn run(
    command: AgentCommand,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<()> {
    match command {
        AgentCommand::List { json } => list(bare, bundles, pure, json).await,
    }
}

async fn list(bare: bool, bundles: Option<&str>, pure: bool, json: bool) -> anyhow::Result<()> {
    if json {
        let catalog = crate::app::installed_agent_catalog(
            &crate::app::builtin_selection_for(bare, bundles)?,
            pure,
        )
        .await?;
        let mut ordinary = catalog.selectable();
        if pure {
            ordinary.retain(|agent| matches!(agent.origin, crate::engine::AgentOrigin::Builtin));
        }
        ordinary.sort_by(|left, right| left.stable_id.cmp(right.stable_id));
        let rows: Vec<serde_json::Value> = ordinary
            .iter()
            .map(|agent| {
                serde_json::json!({
                    "id": agent.stable_id,
                    "mode": agent.selector_mode(),
                    "origin": match agent.origin {
                        crate::engine::AgentOrigin::Builtin => "builtin",
                        crate::engine::AgentOrigin::Bundle { .. } => "bundle",
                    },
                    "description": agent.description,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    let text = list_text(bare, bundles, pure).await?;
    let mut out = std::io::stdout().lock();
    if let Err(error) = out.write_all(text.as_bytes()) {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            return Ok(());
        }
        return Err(error).context("write agent list");
    }
    Ok(())
}

/// Render the catalog's selectable agents, one block each: `id (mode)` plus
/// its origin, then the description when it has one. Private agents (such as
/// the `hya-title` system agent) are excluded; so is anything from disk.
async fn list_text(bare: bool, bundles: Option<&str>, pure: bool) -> anyhow::Result<String> {
    let catalog = crate::app::installed_agent_catalog(
        &crate::app::builtin_selection_for(bare, bundles)?,
        pure,
    )
    .await?;
    let mut ordinary = catalog.selectable();
    if pure {
        ordinary.retain(|agent| matches!(agent.origin, crate::engine::AgentOrigin::Builtin));
    }
    ordinary.sort_by(|left, right| left.stable_id.cmp(right.stable_id));
    let mut text = String::new();
    for agent in ordinary {
        text.push_str(agent.stable_id);
        text.push_str(" (");
        text.push_str(agent.selector_mode());
        text.push(')');
        text.push_str(match agent.origin {
            crate::engine::AgentOrigin::Builtin => " [builtin]\n",
            crate::engine::AgentOrigin::Bundle { .. } => " [bundle]\n",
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

    #[tokio::test]
    async fn list_shows_the_catalog_and_never_disk_agents() {
        crate::bundle_tooling::install_source_preparer();
        // Disk agents must never appear: the listing is catalog-only.
        let dir = std::env::temp_dir().join(format!("hya-agent-list-{}", std::process::id()));
        let agents = dir.join(".claude/agents");
        std::fs::create_dir_all(&agents).expect("create .claude/agents");
        std::fs::write(
            agents.join("tester.md"),
            "---\nname: tester\ndescription: a probe agent\ncategory: quick\n---\nProbe body.\n",
        )
        .expect("write agent file");

        let text = list_text(true, None, false)
            .await
            .expect("render agent list");
        std::fs::remove_dir_all(&dir).ok();
        let names = listed_agent_names(&text);

        assert!(
            names.iter().any(|name| name == "hya-bare"),
            "the built-in primary agent must list:\n{text}"
        );
        assert!(
            !names.iter().any(|name| name == "tester"),
            "tracked disk agent must not appear:\n{text}"
        );
        assert!(
            !text.contains("category: quick"),
            "disk metadata must not surface:\n{text}"
        );
        assert!(
            !names.iter().any(|name| name == "hya-title"),
            "the listing must exclude the system agent hya-title:\n{text}"
        );
    }
}
