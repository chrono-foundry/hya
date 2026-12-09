//! Model and reasoning pins in the base TOML configuration.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use hya_native_v3_wire::domain::ModelRef;
use toml_edit::Item;

use crate::app::config::{read_document, set_value, table_at, write_document};
use crate::engine::{AgentModelConfiguration, AgentOrigin};
use crate::provider::ReasoningEffort;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentFileSettings {
    pub model: Option<String>,
    pub reasoning: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentModelConfigFiles {
    global_file: PathBuf,
}

impl AgentModelConfigFiles {
    #[must_use]
    pub fn new(global_file: PathBuf) -> Self {
        Self { global_file }
    }

    pub(crate) fn global_path(&self) -> &Path {
        &self.global_file
    }

    pub(crate) fn load_with_efforts(
        &self,
        servable: impl Fn(&ModelRef) -> bool,
    ) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
        let s = crate::app::config::EngineSettings::load_at(&self.global_file)?;
        s.agents(&s.categories()?, servable)
    }

    pub fn set_model(
        &self,
        _origin: AgentOrigin<'_>,
        id: &str,
        model: Option<&ModelRef>,
    ) -> anyhow::Result<PathBuf> {
        let (p, _lock) = (&self.global_file, lock_for(&self.global_file)?);
        let mut doc = read_document(p)?;
        if let Some(m) = model {
            let agents = table_at(doc.as_table_mut(), "agents")?;
            set_value(table_at(agents, id)?, "model", m.as_str());
        } else if doc
            .get_mut("agents")
            .and_then(Item::as_table_like_mut)
            .and_then(|a| a.get_mut(id))
            .and_then(Item::as_table_like_mut)
            .and_then(|a| a.remove("model"))
            .is_none()
        {
            return Ok(p.clone());
        }
        write_document(p, &doc)?;
        Ok(p.clone())
    }
}

pub(crate) fn agent_configuration(
    agents: &BTreeMap<String, AgentFileSettings>,
) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
    let (mut cfg, mut efforts) = (AgentModelConfiguration::default(), BTreeMap::new());
    for (id, e) in agents {
        if let Some(m) = &e.model {
            cfg.builtin.insert(id.clone(), ModelRef::new(m));
        }
        if let Some(l) = &e.reasoning {
            let parsed = ReasoningEffort::parse(l)
                .with_context(|| format!("invalid agents.{id}.reasoning: {l}"))?;
            efforts.insert(id.clone(), parsed);
        }
    }
    Ok((cfg, efforts))
}

pub(crate) fn lock_for(path: &Path) -> anyhow::Result<File> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .context("missing file name")?
        .to_string_lossy();
    let lock = parent.join(format!(".{name}.lock"));
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let file = opts.open(&lock)?;
    #[cfg(unix)]
    fs::set_permissions(&lock, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.lock()?;
    Ok(file)
}

pub(crate) fn atomic_replace(
    path: &Path,
    body: &str,
    perms: Option<fs::Permissions>,
) -> anyhow::Result<()> {
    stage_replace(path, body.as_bytes(), perms)?
        .persist(path)
        .map_err(|e| e.error)?;
    Ok(())
}

pub(super) fn stage_replace(
    path: &Path,
    body: &[u8],
    perms: Option<fs::Permissions>,
) -> anyhow::Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(body)?;
    if let Some(p) = perms {
        fs::set_permissions(tmp.path(), p)?;
    }
    tmp.as_file().sync_all()?;
    Ok(tmp)
}
