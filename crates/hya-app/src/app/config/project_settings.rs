//! What the configuration of a Project changes for its own sessions.
use super::layers::{resolve_categories, resolve_mcp};
use super::{EffectiveConfigReport, load_existing_layers, profiles::ConfigSource};
use crate::app::project_mcp::ProjectMcpServer;
use anyhow::Context as _;
use hya_domain::domain::ModelRef;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, serde::Serialize)]
pub(crate) struct ProjectSettings {
    /// The servers that the Project adds, changes or turns off.
    pub mcp: BTreeMap<String, ProjectMcpServer>,
    /// The default model, or the candidates of the role it names, in order.
    pub models: Vec<ModelRef>,
    pub model_role: Option<String>,
    pub agent: Option<String>,
    /// What the Project sets and cannot apply.
    pub warnings: Vec<String>,
    /// Bundles that the Project configures.
    pub bundles: Vec<String>,
}

impl ProjectSettings {
    /// Compare `merged`, which has the files of the trusted Project, with the
    /// configuration of the user alone. Settings that cannot apply are warnings:
    /// they must not keep the Project from opening.
    pub fn new(cfg: &Path, merged: &EffectiveConfigReport) -> Self {
        Self::diff(cfg, merged).unwrap_or_else(|e| Self {
            warnings: vec![format!("project config does not apply: {e:#}")],
            ..Self::default()
        })
    }

    fn diff(cfg: &Path, merged: &EffectiveConfigReport) -> anyhow::Result<Self> {
        let user = load_existing_layers(cfg, &[])?;
        let mut mcp = resolve_mcp(&merged.settings.file)?;
        let same = resolve_mcp(&user.settings.file)?;
        mcp.retain(|name, server| same.get(name) != Some(server));
        let mcp = mcp.into_iter().map(|(name, config)| {
            let dir = project_dir(merged, &name);
            (name, ProjectMcpServer { config, dir })
        });

        let defaults = default_models(merged)?;
        let (models, model_role) = if defaults == default_models(&user)? {
            (Vec::new(), None)
        } else {
            defaults
        };
        let changed = |key: &str| merged.table.get(key) != user.table.get(key);
        let mut out = Self {
            mcp: mcp.collect(),
            models,
            model_role,
            agent: changed("default_agent")
                .then(|| merged.settings.file.default_agent.clone())
                .flatten(),
            ..Self::default()
        };
        let mut ignored = Vec::new();
        for key in merged.table.keys().filter(|key| changed(key)) {
            match key.as_str() {
                "mcp" | "default_model" | "default_agent" | "profile" | "permission_preset" => {}
                // The user's own plugins run for every Project.
                "plugins" => {
                    let known = &user.settings.file.plugins;
                    let differs =
                        |id: &String| table(merged, key).get(id) != table(&user, key).get(id);
                    let ids = known.keys().filter(|id| differs(id));
                    ignored.extend(ids.map(|id| format!("plugins.{id}")));
                }
                // A role applies where the default model names it.
                "roles" if !out.models.is_empty() => {}
                "bundles" => {
                    let known = table(&user, key);
                    for (id, value) in table(merged, key) {
                        if known.get(&id) == Some(&value) {
                        } else if id.contains('/') {
                            out.bundles.push(id);
                        } else {
                            ignored.push(format!("bundles.{id}"));
                        }
                    }
                }
                other => ignored.push(other.to_owned()),
            }
        }
        out.warnings.extend(ignored.into_iter().map(|key| {
            format!(
                "project config sets `{key}`, which has no effect there; move it to your user configuration"
            )
        }));
        Ok(out)
    }
}

fn table(report: &EffectiveConfigReport, key: &str) -> toml::Table {
    let table = report.table.get(key).and_then(toml::Value::as_table);
    table.cloned().unwrap_or_default()
}

/// The root whose files configure the MCP server `name`.
fn project_dir(report: &EffectiveConfigReport, name: &str) -> Option<PathBuf> {
    let prefix = ["mcp".to_owned(), name.to_owned()];
    let sources = report.provenance.iter();
    let mut roots = sources
        .filter(|(path, _)| path.starts_with(&prefix))
        .flat_map(|(path, sources)| sources.iter().map(move |source| (path, source)))
        .filter_map(|(path, source)| match source {
            ConfigSource::ProjectShared(file) | ConfigSource::ProjectLocal(file) => {
                Some((path, file.parent()?.parent()?.to_path_buf()))
            }
            _ => None,
        });
    let first = roots.next()?;
    let command = std::iter::once(first.clone())
        .chain(roots)
        .find(|(path, _)| path.last().is_some_and(|key| key == "command"));
    Some(command.unwrap_or(first).1)
}

fn default_models(
    report: &EffectiveConfigReport,
) -> anyhow::Result<(Vec<ModelRef>, Option<String>)> {
    let file = &report.settings.file;
    let Some(model) = &file.default_model else {
        return Ok((Vec::new(), None));
    };
    let Some(role) = model.strip_prefix('@') else {
        return Ok((vec![ModelRef::new(model)], None));
    };
    let found = resolve_categories(file)?
        .resolve(role)
        .with_context(|| format!("unknown role @{role}"))?;
    Ok((found.fallback_chain, Some(found.category)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_the_project_changes_and_names_what_it_cannot() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (cfg, root) = (tmp.path().join("config.toml"), tmp.path().join("project"));
        std::fs::create_dir_all(root.join(".hya"))?;
        std::fs::write(
            &cfg,
            "schema_version = 3\ndefault_model = 'a/user'\n[mcp.same]\ncommand = ['x']\n[mcp.off]\ncommand = ['y']\n",
        )?;
        let load = |project: &str| -> anyhow::Result<ProjectSettings> {
            std::fs::write(root.join(".hya/config.toml"), project)?;
            let merged = load_existing_layers(&cfg, std::slice::from_ref(&root))?;
            Ok(ProjectSettings::new(&cfg, &merged))
        };
        let none = load("")?;
        assert!(none.mcp.is_empty() && none.models.is_empty() && none.agent.is_none());
        assert!(none.warnings.is_empty() && none.bundles.is_empty());

        let set = load(
            "default_model = '@fast'\ndefault_agent = 'lead'\nreasoning = 'high'\n[roles]\nfast = ['b/one', 'b/two']\n[mcp.same]\ncommand = ['x']\n[mcp.off]\nenabled = false\n[mcp.own]\ncommand = ['z']\n[context]\ncompact_max_context = 9000\n[bundles.builtin]\nenable = ['hya/network']\n[bundles.'acme/own']\nk = 1\n",
        )?;
        assert_eq!(set.models, [ModelRef::new("b/one"), ModelRef::new("b/two")]);
        assert_eq!(set.agent.as_deref(), Some("lead"));
        assert_eq!(set.model_role.as_deref(), Some("fast"));
        // A role is distinct from a fixed default even if expansion gives the same model.
        let same = load("default_model = '@same'\n[roles]\nsame = 'a/user'\n")?;
        assert_eq!(same.model_role.as_deref(), Some("same"));
        assert_eq!(same.models, [ModelRef::new("a/user")]);
        assert_eq!(set.mcp.keys().collect::<Vec<_>>(), ["off", "own"]);
        assert_eq!(set.mcp["own"].dir.as_ref(), Some(&root));
        let named = |key: &str| set.warnings.iter().any(|w| w.contains(&format!("`{key}`")));
        assert!(named("bundles.builtin") && named("context") && named("reasoning"));
        assert_eq!(set.warnings.len(), 3, "{:?}", set.warnings);
        assert_eq!(set.bundles, ["acme/own"]);

        let typo = load("default_model = '@nope'\n")?;
        assert!(typo.models.is_empty() && typo.warnings[0].contains("@nope"));
        Ok(())
    }
}
