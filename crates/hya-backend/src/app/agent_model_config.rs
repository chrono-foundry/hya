//! Model and reasoning pins in the base TOML configuration.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::engine::{AgentModelConfiguration, AgentOrigin};
use anyhow::{Context as _, anyhow, bail};

use hya_native_v3_wire::domain::ModelRef;
use hya_provider::ReasoningEffort;
use toml_edit::Item;

use crate::app::config::edit::{read_document, set_value, table_at, write_document};

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentFileSettings {
    pub model: Option<String>,
    pub reasoning: Option<String>,
}

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

/// Model pins indexed by stable agent ID in one base config.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentModelConfigFiles {
    global_file: PathBuf,
}

impl AgentModelConfigFiles {
    /// Construct model configuration storage rooted at `global_file`.
    #[must_use]
    pub fn new(global_file: PathBuf) -> Self {
        Self { global_file }
    }

    /// Return the active base configuration path.
    #[must_use]
    pub(crate) fn global_path(&self) -> &Path {
        &self.global_file
    }

    /// Load configured agent models.
    ///
    /// # Errors
    /// The config is unreadable or invalid.
    pub(crate) fn load(&self) -> anyhow::Result<AgentModelConfiguration> {
        Ok(self.load_with_efforts(|_| true)?.0)
    }

    pub(crate) fn load_with_efforts(
        &self,
        is_servable: impl Fn(&ModelRef) -> bool,
    ) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
        let settings = crate::app::config::EngineSettings::load_at(&self.global_file)?;
        settings.agents(&settings.categories()?, is_servable)
    }

    /// Set or clear a stable agent ID's model under `agents`.
    ///
    /// # Errors
    /// The config could not be read, validated, locked, or written.
    pub fn set_model(
        &self,
        _origin: AgentOrigin<'_>,
        agent_id: &str,
        model: Option<&ModelRef>,
    ) -> anyhow::Result<PathBuf> {
        let path = &self.global_file;
        let _lock = lock_for(path)?;
        let mut doc = read_document(path)?;
        if let Some(model) = model {
            let agents = table_at(doc.as_table_mut(), "agents")?;
            let agent = table_at(agents, agent_id)?;
            set_value(agent, "model", model.as_str());
        } else {
            let Some(agent) = doc
                .get_mut("agents")
                .and_then(Item::as_table_like_mut)
                .and_then(|agents| agents.get_mut(agent_id))
                .and_then(Item::as_table_like_mut)
            else {
                return Ok(path.clone());
            };
            if agent.remove("model").is_none() {
                return Ok(path.clone());
            }
        }
        write_document(path, &doc)?;
        Ok(path.clone())
    }
}

pub(crate) fn agent_configuration(
    agents: &BTreeMap<String, AgentFileSettings>,
) -> anyhow::Result<(AgentModelConfiguration, BTreeMap<String, ReasoningEffort>)> {
    let mut configuration = AgentModelConfiguration::default();
    let mut efforts = BTreeMap::new();
    for (id, entry) in agents {
        if let Some(model) = &entry.model {
            configuration
                .builtin
                .insert(id.clone(), ModelRef::new(model));
        }
        if let Some(label) = &entry.reasoning {
            let effort = ReasoningEffort::parse(label)
                .with_context(|| format!("invalid agents.{id}.reasoning: {label}"))?;
            efforts.insert(id.clone(), effort);
        }
    }
    Ok((configuration, efforts))
}

fn ensure_parent(path: &Path) -> anyhow::Result<PathBuf> {
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(&parent)
            .with_context(|| format!("create configuration directory {}", parent.display()))?;
    }
    Ok(parent)
}

pub(crate) fn lock_for(path: &Path) -> anyhow::Result<File> {
    ensure_parent(path)?;
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("configuration path {} has no file name", path.display()))?
        .to_string_lossy();
    let lock_path = parent.join(format!(".{file_name}.lock"));
    let mut options = OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let file = options
        .open(&lock_path)
        .with_context(|| format!("open configuration lock {}", lock_path.display()))?;
    set_private_permissions(&lock_path)
        .with_context(|| format!("protect configuration lock {}", lock_path.display()))?;
    file.lock()
        .with_context(|| format!("lock configuration {}", path.display()))?;
    Ok(file)
}

pub(crate) fn atomic_replace(
    path: &Path,
    contents: &str,
    permissions: Option<std::fs::Permissions>,
) -> anyhow::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    let file_name = path
        .file_name()
        .ok_or_else(|| anyhow!("configuration path {} has no file name", path.display()))?
        .to_string_lossy();

    let (temporary_path, mut temporary) = create_temporary(parent, &file_name)?;
    let result = (|| -> anyhow::Result<()> {
        temporary.write_all(contents.as_bytes()).with_context(|| {
            format!("write temporary configuration {}", temporary_path.display())
        })?;
        if let Some(permissions) = permissions {
            fs::set_permissions(&temporary_path, permissions)
                .with_context(|| format!("preserve permissions on {}", temporary_path.display()))?;
        } else {
            set_private_permissions(&temporary_path).with_context(|| {
                format!("protect new configuration {}", temporary_path.display())
            })?;
        }
        temporary.sync_all().with_context(|| {
            format!("sync temporary configuration {}", temporary_path.display())
        })?;
        drop(temporary);
        fs::rename(&temporary_path, path)
            .with_context(|| format!("replace configuration {}", path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result
}

fn create_temporary(parent: &Path, file_name: &str) -> anyhow::Result<(PathBuf, File)> {
    for _ in 0..1024 {
        let serial = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp-{}-{serial}", std::process::id()));
        let mut options = OpenOptions::new();
        options.create_new(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("create temporary configuration {}", candidate.display())
                });
            }
        }
    }
    bail!(
        "could not allocate a temporary configuration file beside {}",
        parent.display()
    );
}

fn set_private_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
    }
    #[cfg(not(unix))]
    {
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_readonly(false);
        fs::set_permissions(path, permissions)
    }
}
