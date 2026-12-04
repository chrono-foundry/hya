//! User-local permission rules and Project trust.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

use anyhow::Context as _;
use hya_tool::{Action, ParsedRule, PermissionModel, PermissionPolicy, PermissionRuleSpec};
use serde::{Deserialize, Deserializer};
use sha2::{Digest as _, Sha256};
use toml_edit::{Array, DocumentMut, Item, TableLike};

pub use hya_tool::{ProjectTrust, ProjectTrustStatus};

/// Header for a new user permissions file.
pub(crate) const DEFAULT_PERMISSIONS_TOML: &str =
    "#:schema https://hya.ed-aisys.com/schema/v3/permissions.json\nschema_version = 1\n";

const PERMISSIONS_CONFIG_ENV: &str = "HYA_PERMISSIONS_CONFIG";

fn model(label: &str) -> Option<PermissionModel> {
    match label {
        "danger" => Some(PermissionModel::Bypass),
        _ => PermissionModel::from_label(label),
    }
}

fn mode<'de, D: Deserializer<'de>>(d: D) -> Result<PermissionModel, D::Error> {
    model(&String::deserialize(d)?)
        .ok_or_else(|| serde::de::Error::custom("invalid permission mode"))
}

fn optional_mode<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PermissionModel>, D::Error> {
    mode(d).map(Some)
}

/// The user-local permissions file, independent of repository configuration.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PermissionsFile {
    /// On-disk schema version, currently 1.
    pub schema_version: u32,
    /// Global fallback mode.
    #[serde(default, deserialize_with = "mode")]
    pub default_mode: PermissionModel,
    /// Whether bypass mode also skips explicit denials.
    #[serde(default)]
    pub bypass_ignores_deny: bool,
    /// Global deny rules.
    #[serde(default)]
    pub deny: Vec<String>,
    /// Global ask rules.
    #[serde(default)]
    pub ask: Vec<String>,
    /// Global allow rules.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Selectors saved from a grouped approval.
    #[serde(default)]
    remembered: Vec<RememberedRule>,
    /// Globally authorized external directories.
    #[serde(default)]
    pub additional_directories: Vec<PathBuf>,
    /// Named policy additions selected by user configuration.
    #[serde(default)]
    pub presets: BTreeMap<String, PermissionPresetConfig>,
    /// Policy and trust keyed by canonical Project root.
    #[serde(default)]
    pub projects: BTreeMap<String, ProjectPermissionsConfig>,
}

/// Rules and overrides for one named permission preset.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct PermissionPresetConfig {
    /// Override the global fallback mode.
    #[serde(deserialize_with = "optional_mode")]
    pub default_mode: Option<PermissionModel>,
    /// Override the global bypass behavior.
    pub bypass_ignores_deny: Option<bool>,
    /// Additional deny rules.
    pub deny: Vec<String>,
    /// Additional ask rules.
    pub ask: Vec<String>,
    /// Additional allow rules.
    pub allow: Vec<String>,
    /// Additional authorized external directories.
    pub additional_directories: Vec<PathBuf>,
}

/// Rules and trust for one canonical Project root.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectPermissionsConfig {
    /// Recorded trust decision, if any.
    pub trust: ProjectTrustStatus,
    /// RFC 3339 timestamp of the last trust write.
    pub updated_at: Option<String>,
    /// Override the preset or global fallback mode.
    #[serde(deserialize_with = "optional_mode")]
    pub default_mode: Option<PermissionModel>,
    /// Override the preset or global bypass behavior.
    pub bypass_ignores_deny: Option<bool>,
    /// Additional deny rules.
    pub deny: Vec<String>,
    /// Additional ask rules.
    pub ask: Vec<String>,
    /// Additional allow rules.
    pub allow: Vec<String>,
    /// Selectors saved from a grouped approval.
    #[serde(default)]
    remembered: Vec<RememberedRule>,
    /// Additional authorized external directories.
    pub additional_directories: Vec<PathBuf>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RememberedRule {
    rule: String,
    pub(crate) action: Action,
    pattern: Option<String>,
}

impl RememberedRule {
    pub(crate) fn selector(&self) -> anyhow::Result<(&str, bool)> {
        let (tool, pattern) = remembered_pattern(&self.rule)
            .with_context(|| format!("invalid remembered permission rule {}", self.rule))?;
        let selector = self.pattern.as_deref().unwrap_or(pattern);
        anyhow::ensure!(
            self.pattern.is_none() || matches!(self.action, Action::Tool | Action::Mcp),
            "alternate selector requires a Tool or Mcp rule"
        );
        let normalized = match self.action.as_str() {
            "bash_simple" => tool == "Bash" && pattern.ends_with(" *"),
            "bash_exact" => tool == "Bash",
            "webfetch_origin" => tool == "WebFetch" && pattern.ends_with("/*"),
            "websearch_exact" => tool == "WebSearch",
            _ => false,
        };
        let exact = if self.action == Action::ExternalDirectory {
            !pattern.contains('\\')
                && ParsedRule::parse(&hya_tool::format_rule_for_grant(
                    Action::ExternalDirectory,
                    pattern,
                ))
                .is_ok()
        } else {
            !selector.is_empty() && !selector.contains('*')
        };
        anyhow::ensure!(
            normalized || exact,
            "invalid remembered permission rule {}",
            self.rule
        );
        Ok((selector, normalized))
    }
}

fn remembered_pattern(rule: &str) -> Option<(&str, &str)> {
    rule.strip_suffix(')')
        .and_then(|rule| rule.split_once('('))
        .filter(|(tool, pattern)| !tool.is_empty() && !pattern.is_empty())
}

impl PermissionsFile {
    pub(crate) fn remembered<'a>(
        &'a self,
        roots: &[PathBuf],
    ) -> anyhow::Result<Vec<&'a RememberedRule>> {
        if roots.is_empty() {
            return Ok(self.remembered.iter().collect());
        }
        let mut rules = Vec::new();
        for root in roots {
            if let Some(project) = self.projects.get(&project_key(root)?) {
                rules.extend(&project.remembered);
            }
        }
        Ok(rules)
    }
}

/// Resolve the user permissions path relative to the layer that declared it.
pub(crate) fn permissions_path_from_report(
    config_path: &Path,
    report: &super::EffectiveConfigReport,
) -> PathBuf {
    super::layers::user_file_path(
        config_path,
        report,
        PERMISSIONS_CONFIG_ENV,
        "permissions_file",
        report.settings.file.permissions_file.as_deref(),
        "permissions.toml",
    )
}

/// Resolve the permissions file for the active user config and profile.
pub(crate) fn active_permissions_path() -> anyhow::Result<PathBuf> {
    path_for_config(&super::active_config_path())
}

pub(crate) fn path_for_config(config_path: &Path) -> anyhow::Result<PathBuf> {
    if let Some(path) = std::env::var_os(PERMISSIONS_CONFIG_ENV).filter(|path| !path.is_empty()) {
        return Ok(path.into());
    }
    let report = super::load_existing_layers(config_path, &[])?;
    Ok(permissions_path_from_report(config_path, &report))
}

static CLI_TRUST: RwLock<ProjectTrustStatus> = RwLock::new(None);

/// Set the in-memory Project trust override for this invocation.
pub(crate) fn set_cli_trust_override(trust: ProjectTrustStatus) {
    *CLI_TRUST
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = trust;
}

pub(crate) fn cli_trust_override() -> ProjectTrustStatus {
    *CLI_TRUST
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) use crate::engine::catalog_scope::canonical_project_path as canonical_path;

fn project_key(path: &Path) -> anyhow::Result<String> {
    canonical_path(path)?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("Project root is not a UTF-8 path: {}", path.display()))
}

fn parse(raw: &str) -> anyhow::Result<PermissionsFile> {
    let mut file: PermissionsFile = toml::from_str(raw).map_err(|error| {
        anyhow::anyhow!(
            "parse permissions.toml: {}",
            super::file::format_toml_error(&error, raw)
        )
    })?;
    anyhow::ensure!(
        file.schema_version == 1,
        "permissions.toml requires schema_version = 1"
    );
    for (key, entry) in std::mem::take(&mut file.projects) {
        anyhow::ensure!(
            Path::new(&key).is_absolute(),
            "expected an absolute Project root: {key}"
        );
        let canonical = project_key(Path::new(&key))?;
        anyhow::ensure!(
            file.projects.insert(canonical.clone(), entry).is_none(),
            "multiple permissions tables resolve to Project root {canonical}"
        );
    }
    Ok(file)
}

fn read(path: &Path) -> anyhow::Result<(Option<fs::Metadata>, String)> {
    use std::io::Read as _;
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((None, DEFAULT_PERMISSIONS_TOML.into()));
        }
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    let metadata = file.metadata()?;
    let mut raw = String::new();
    file.read_to_string(&mut raw)
        .with_context(|| format!("read {}", path.display()))?;
    Ok((Some(metadata), raw))
}

/// A read-only trust decision and the names of present repository artifacts.
#[derive(Debug)]
pub(crate) struct ProjectTrustSnapshot {
    /// Canonical Project directory.
    pub canonical_path: PathBuf,
    /// Absent when no decision was recorded.
    pub trust: ProjectTrustStatus,
    /// Repository-relative paths that exist.
    pub detected_artifacts: Vec<String>,
}

/// Inspect trust and probe artifact paths without reading repository files.
pub(crate) fn inspect_project_trust(
    config_path: &Path,
    project_dir: &Path,
) -> anyhow::Result<ProjectTrustSnapshot> {
    let path = path_for_config(config_path)?;
    let file = parse(&read(&path)?.1)?;
    inspect_trust_snapshot(&file, project_dir)
}

fn recorded_trust(file: &PermissionsFile, canonical: &Path) -> ProjectTrustStatus {
    let trust_at = |path: &Path| {
        path.to_str()
            .and_then(|key| file.projects.get(key))
            .and_then(|entry| entry.trust)
    };
    if canonical
        .ancestors()
        .any(|path| trust_at(path) == Some(ProjectTrust::None))
    {
        Some(ProjectTrust::None)
    } else {
        trust_at(canonical)
    }
}

pub(crate) fn inspect_trust_snapshot(
    file: &PermissionsFile,
    project_dir: &Path,
) -> anyhow::Result<ProjectTrustSnapshot> {
    let canonical_path = canonical_path(project_dir)?;
    let trust = recorded_trust(file, &canonical_path);
    let mut detected_artifacts = Vec::new();
    for artifact in [
        ".hya/config.toml",
        ".hya/config.local.toml",
        ".hya/bundles",
        ".hya/plugins",
        ".hya/workflows",
        ".hya/commands",
        ".hya/skills",
        ".agents/skills",
    ] {
        if canonical_path.join(artifact).try_exists()? {
            detected_artifacts.push(artifact.into());
        }
    }
    Ok(ProjectTrustSnapshot {
        canonical_path,
        trust,
        detected_artifacts,
    })
}

/// Trust decisions relevant to a multi-root Project binding.
#[derive(Debug, Default)]
pub(crate) struct RootsTrust {
    /// At least one root is explicitly blocked.
    pub has_blocked: bool,
    /// Roots that may contribute repository resources, in Project order.
    pub trusted_all_roots: Vec<PathBuf>,
    /// Roots without a recorded decision.
    pub undecided_roots: Vec<PathBuf>,
}

/// Evaluate each root independently against recorded user trust.
pub(crate) fn effective_roots_trust(file: &PermissionsFile, roots: &[PathBuf]) -> RootsTrust {
    roots_trust(file, roots, None)
}

/// Evaluate root trust with the invocation override, preserving recorded blocks.
pub(crate) fn runtime_roots_trust(file: &PermissionsFile, roots: &[PathBuf]) -> RootsTrust {
    roots_trust(file, roots, cli_trust_override())
}

fn roots_trust(
    file: &PermissionsFile,
    roots: &[PathBuf],
    override_trust: ProjectTrustStatus,
) -> RootsTrust {
    let mut result = RootsTrust::default();
    for root in roots {
        let Ok(canonical) = canonical_path(root) else {
            result.has_blocked = true;
            continue;
        };
        let recorded = recorded_trust(file, &canonical);
        if recorded.is_none() {
            result.undecided_roots.push(root.clone());
        }
        match recorded {
            Some(ProjectTrust::None) => result.has_blocked = true,
            _ => match override_trust.or(recorded) {
                Some(ProjectTrust::None) => result.has_blocked = true,
                Some(ProjectTrust::All) => result.trusted_all_roots.push(root.clone()),
                Some(ProjectTrust::Limited) | None => {}
            },
        }
    }
    result
}

pub(crate) fn path_is_blocked(file: &PermissionsFile, path: &Path) -> anyhow::Result<bool> {
    Ok(cli_trust_override() == Some(ProjectTrust::None)
        || recorded_trust(file, &canonical_path(path)?) == Some(ProjectTrust::None))
}

fn mode_rank(mode: PermissionModel) -> u8 {
    match mode {
        PermissionModel::DontAsk => 0,
        PermissionModel::Strict => 1,
        PermissionModel::Plan => 2,
        PermissionModel::Default => 3,
        PermissionModel::AcceptEdits => 4,
        PermissionModel::Allow => 5,
        PermissionModel::Bypass => 6,
        PermissionModel::Danger => 7,
    }
}

fn compile(mut spec: PermissionRuleSpec) -> anyhow::Result<PermissionPolicy> {
    let mut existing = Vec::new();
    for dir in spec.additional_directories {
        anyhow::ensure!(
            dir.is_absolute(),
            "expected an absolute additional directory: {}",
            dir.display()
        );
        match fs::metadata(&dir) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.is_dir(),
                    "additional directory is not a directory: {}",
                    dir.display()
                );
                existing.push(dir);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(directory = %dir.display(), "skipping missing additional permission directory");
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect additional directory {}", dir.display()));
            }
        }
    }
    spec.additional_directories = existing;
    Ok(PermissionPolicy::compile(spec)?)
}

/// Compile global, selected preset, and matching Project rules into one policy.
pub(crate) fn compile_effective_policy(
    file: &PermissionsFile,
    preset: Option<&str>,
    project_roots: &[PathBuf],
    cli_mode_override: Option<PermissionModel>,
) -> anyhow::Result<PermissionPolicy> {
    compile(effective_permission_spec(
        file,
        preset,
        project_roots,
        cli_mode_override,
    )?)
}

/// Merge the user, selected preset, and matching Project permission settings.
pub fn effective_permission_spec(
    file: &PermissionsFile,
    preset: Option<&str>,
    project_roots: &[PathBuf],
    cli_mode_override: Option<PermissionModel>,
) -> anyhow::Result<PermissionRuleSpec> {
    let mut spec = PermissionRuleSpec {
        default_mode: file.default_mode,
        bypass_ignores_deny: file.bypass_ignores_deny,
        deny: file.deny.clone(),
        ask: file.ask.clone(),
        allow: file.allow.clone(),
        additional_directories: file.additional_directories.clone(),
        project_trust: if project_roots.is_empty() {
            None
        } else {
            let trust = runtime_roots_trust(file, project_roots);
            Some(if trust.has_blocked {
                ProjectTrust::None
            } else if trust.trusted_all_roots.len() == project_roots.len() {
                ProjectTrust::All
            } else {
                ProjectTrust::Limited
            })
        },
    };
    if let Some(name) = preset {
        let preset = file
            .presets
            .get(name)
            .with_context(|| format!("unknown permission preset {name:?}"))?;
        spec.default_mode = preset.default_mode.unwrap_or(spec.default_mode);
        spec.bypass_ignores_deny = preset
            .bypass_ignores_deny
            .unwrap_or(spec.bypass_ignores_deny);
        spec.deny.extend_from_slice(&preset.deny);
        spec.ask.extend_from_slice(&preset.ask);
        spec.allow.extend_from_slice(&preset.allow);
        spec.additional_directories
            .extend_from_slice(&preset.additional_directories);
    }
    let mut project_mode = None;
    let mut bypass_ignores_deny = None;
    for root in project_roots {
        let project = file.projects.get(&project_key(root)?);
        let root_bypass_ignores_deny = project
            .and_then(|project| project.bypass_ignores_deny)
            .unwrap_or(spec.bypass_ignores_deny);
        bypass_ignores_deny = Some(bypass_ignores_deny.unwrap_or(true) && root_bypass_ignores_deny);
        if let Some(project) = project {
            if let Some(mode) = project.default_mode {
                project_mode = Some(project_mode.map_or(mode, |previous| {
                    if mode_rank(mode) < mode_rank(previous) {
                        mode
                    } else {
                        previous
                    }
                }));
            }
            spec.deny.extend_from_slice(&project.deny);
            spec.ask.extend_from_slice(&project.ask);
            spec.allow.extend_from_slice(&project.allow);
            spec.additional_directories
                .extend_from_slice(&project.additional_directories);
        }
    }
    spec.default_mode = cli_mode_override
        .or(project_mode)
        .unwrap_or(spec.default_mode);
    spec.bypass_ignores_deny = bypass_ignores_deny.unwrap_or(spec.bypass_ignores_deny);
    Ok(spec)
}

fn validate(file: &PermissionsFile) -> anyhow::Result<()> {
    let mut spec = PermissionRuleSpec {
        deny: file.deny.clone(),
        ask: file.ask.clone(),
        allow: file.allow.clone(),
        additional_directories: file.additional_directories.clone(),
        ..PermissionRuleSpec::default()
    };
    for preset in file.presets.values() {
        spec.deny.extend_from_slice(&preset.deny);
        spec.ask.extend_from_slice(&preset.ask);
        spec.allow.extend_from_slice(&preset.allow);
        spec.additional_directories
            .extend_from_slice(&preset.additional_directories);
    }
    for project in file.projects.values() {
        spec.deny.extend_from_slice(&project.deny);
        spec.ask.extend_from_slice(&project.ask);
        spec.allow.extend_from_slice(&project.allow);
        spec.additional_directories
            .extend_from_slice(&project.additional_directories);
    }
    for rule in file.remembered.iter().chain(
        file.projects
            .values()
            .flat_map(|project| &project.remembered),
    ) {
        rule.selector()?;
    }
    compile(spec)?;
    Ok(())
}

#[derive(Debug, PartialEq)]
struct Stamp {
    modified: Option<SystemTime>,
    hash: [u8; 32],
}

fn stamp(metadata: Option<fs::Metadata>, raw: &str) -> Stamp {
    Stamp {
        modified: metadata.and_then(|metadata| metadata.modified().ok()),
        hash: Sha256::digest(raw.as_bytes()).into(),
    }
}

#[derive(Debug)]
struct StoreState {
    attempted: Stamp,
    snapshot: Arc<PermissionsFile>,
}

/// Reloadable user permissions file with a last-valid snapshot.
#[derive(Debug)]
pub struct PermissionsStore {
    path: PathBuf,
    preset: Option<String>,
    state: Mutex<StoreState>,
}

impl PermissionsStore {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Open and validate the permissions file, using defaults when absent.
    pub fn open(path: PathBuf) -> anyhow::Result<Self> {
        Self::with_preset(path, None)
    }

    pub(crate) fn with_preset(path: PathBuf, preset: Option<String>) -> anyhow::Result<Self> {
        let (metadata, raw) = read(&path)?;
        let snapshot = parse(&raw).with_context(|| format!("load {}", path.display()))?;
        validate(&snapshot)
            .and_then(|()| compile_effective_policy(&snapshot, preset.as_deref(), &[], None))
            .with_context(|| format!("validate {}", path.display()))?;
        Ok(Self {
            path,
            preset,
            state: Mutex::new(StoreState {
                attempted: stamp(metadata, &raw),
                snapshot: Arc::new(snapshot),
            }),
        })
    }

    /// The last valid snapshot, even after a failed reload.
    pub fn snapshot(&self) -> Arc<PermissionsFile> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .snapshot
            .clone()
    }

    /// Publish changed, valid contents. Invalid changes retain the previous snapshot.
    pub(crate) fn reload_if_changed(&self) -> anyhow::Result<bool> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (metadata, raw) = read(&self.path)?;
        let current = stamp(metadata, &raw);
        if state.attempted == current {
            return Ok(false);
        }
        let same_content = state.attempted.hash == current.hash;
        state.attempted = current;
        if same_content {
            return Ok(false);
        }
        let file = parse(&raw).with_context(|| format!("reload {}", self.path.display()))?;
        validate(&file)?;
        compile_effective_policy(&file, self.preset.as_deref(), &[], None)?;
        state.snapshot = Arc::new(file);
        Ok(true)
    }
}

/// Rule precedence bucket in the permissions file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuleBucket {
    /// Explicit denial.
    Deny,
    /// Require approval.
    Ask,
    /// Explicit grant.
    Allow,
}

impl RuleBucket {
    /// TOML key of this bucket.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Deny => "deny",
            Self::Ask => "ask",
            Self::Allow => "allow",
        }
    }
}

const BUCKETS: [RuleBucket; 3] = [RuleBucket::Deny, RuleBucket::Ask, RuleBucket::Allow];

/// Scope in which a rule is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PermissionRuleScope {
    /// User-wide rule.
    Global,
    /// Rule for a canonical Project root.
    Project(PathBuf),
}

/// A durable rule and its source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StoredPermissionRule {
    /// Stable identifier derived from scope, bucket, and rule text.
    pub id: String,
    /// Rule's source scope.
    pub scope: PermissionRuleScope,
    /// Rule's precedence bucket.
    pub bucket: RuleBucket,
    /// Exact TOML rule string.
    pub rule: String,
    remembered_action: Option<Action>,
}

impl StoredPermissionRule {
    /// Remove precisely this listed rule.
    pub(crate) fn remove(&self, config_path: &Path) -> anyhow::Result<bool> {
        let dir = match &self.scope {
            PermissionRuleScope::Global => None,
            PermissionRuleScope::Project(dir) => Some(dir.as_path()),
        };
        edit_permission_rule(
            config_path,
            dir,
            Some(self.bucket),
            &self.rule,
            self.remembered_action.as_ref(),
            true,
        )
    }
}

fn edit(
    config_path: &Path,
    edit: impl FnOnce(&mut DocumentMut) -> anyhow::Result<bool>,
) -> anyhow::Result<(PathBuf, bool)> {
    let path = path_for_config(config_path)?;
    let _lock = crate::app::agent_model_config::lock_for(&path)?;
    let (_, raw) = read(&path)?;
    validate(&parse(&raw)?)?;
    let mut document: DocumentMut = raw
        .parse()
        .map_err(|_| anyhow::anyhow!("cannot edit {}", path.display()))?;
    let changed = edit(&mut document)?;
    if changed {
        let rendered = document.to_string();
        validate(&parse(&rendered)?)?;
        crate::app::agent_model_config::atomic_replace(&path, &rendered, None)?;
    }
    Ok((path, changed))
}

fn ensure_child<'a>(
    table: &'a mut dyn TableLike,
    key: &str,
    inline: bool,
) -> anyhow::Result<&'a mut dyn TableLike> {
    if !table.contains_key(key) {
        let child = if inline {
            Item::Value(toml_edit::InlineTable::new().into())
        } else {
            let mut child = toml_edit::Table::new();
            child.set_implicit(true);
            Item::Table(child)
        };
        table.insert(key, child);
    }
    table
        .get_mut(key)
        .and_then(Item::as_table_like_mut)
        .context("expected a permissions table")
}

fn scope_table<'a>(
    doc: &'a mut DocumentMut,
    key: Option<&str>,
) -> anyhow::Result<&'a mut dyn TableLike> {
    let table = doc.as_table_mut();
    match key {
        None => Ok(table),
        Some(key) => {
            let inline = table.get("projects").is_some_and(Item::is_inline_table);
            let projects = ensure_child(table, "projects", false)?;
            // Edit a hand-written alias in place to preserve its comments.
            let existing = projects.iter().find_map(|(spelling, _)| {
                project_key(Path::new(spelling))
                    .ok()
                    .filter(|canonical| canonical == key)
                    .map(|_| spelling.to_owned())
            });
            ensure_child(projects, existing.as_deref().unwrap_or(key), inline)
        }
    }
}

fn set_value(table: &mut dyn TableLike, key: &str, value: &str) {
    let mut replacement = toml_edit::Value::from(value);
    if let Some(existing) = table.get_mut(key).and_then(Item::as_value_mut) {
        *replacement.decor_mut() = existing.decor().clone();
        *existing = replacement;
    } else {
        table.insert(key, Item::Value(replacement));
    }
}

/// Record Project trust and its update timestamp; return the permissions path.
pub fn set_project_trust(
    config_path: &Path,
    project_dir: &Path,
    trust: ProjectTrust,
) -> anyhow::Result<PathBuf> {
    let key = project_key(project_dir)?;
    edit(config_path, |doc| {
        let table = scope_table(doc, Some(&key))?;
        set_value(table, "trust", trust.as_str());
        let now = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)?;
        set_value(table, "updated_at", &now);
        Ok(true)
    })
    .map(|(path, _)| path)
}

/// Add a rule to a bucket, returning false if it was already present.
pub(crate) fn add_permission_rule(
    config_path: &Path,
    project_dir: Option<&Path>,
    bucket: RuleBucket,
    rule: &str,
) -> anyhow::Result<bool> {
    ParsedRule::parse(rule)?;
    let key = project_dir.map(project_key).transpose()?;
    edit(config_path, |doc| {
        let table = scope_table(doc, key.as_deref())?;
        let key = bucket.as_str();
        if !table.contains_key(key) {
            table.insert(key, toml_edit::value(Array::new()));
        }
        let array = table
            .get_mut(key)
            .and_then(Item::as_array_mut)
            .context("expected a rule array")?;
        if array.iter().any(|value| value.as_str() == Some(rule)) {
            return Ok(false);
        }
        array.push(rule);
        Ok(true)
    })
    .map(|(_, changed)| changed)
}

pub(crate) fn add_remembered_rule(
    config_path: &Path,
    project_dir: Option<&Path>,
    action: Action,
    rule: &str,
    pattern: &str,
) -> anyhow::Result<()> {
    let key = project_dir.map(project_key).transpose()?;
    edit(config_path, |doc| {
        let table = scope_table(doc, key.as_deref())?;
        if !table.contains_key("remembered") {
            table.insert("remembered", toml_edit::value(Array::new()));
        }
        let rules = table
            .get_mut("remembered")
            .and_then(rule_array_mut)
            .context("expected a remembered rule array")?;
        if rules
            .iter()
            .any(|value| remembered_matches(value, rule, Some(&action)))
        {
            return Ok(false);
        }
        let mut entry = toml_edit::InlineTable::new();
        entry.insert("rule", rule.into());
        entry.insert("action", action.as_str().into());
        if remembered_pattern(rule).is_some_and(|(_, display)| display != pattern) {
            entry.insert("pattern", pattern.into());
        }
        rules.push(entry);
        Ok(true)
    })?;
    Ok(())
}

fn rule_array_mut(item: &mut Item) -> Option<&mut Array> {
    if item.is_array_of_tables() {
        item.make_value();
    }
    item.as_array_mut()
}

fn remembered_matches(value: &toml_edit::Value, rule: &str, action: Option<&Action>) -> bool {
    value.as_inline_table().is_some_and(|entry| {
        entry.get("rule").and_then(toml_edit::Value::as_str) == Some(rule)
            && action.is_none_or(|action| {
                entry
                    .get("action")
                    .and_then(toml_edit::Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(action.as_str()))
            })
    })
}

/// Remove all exact matches in the selected bucket or all buckets of a scope.
pub(crate) fn remove_permission_rule(
    config_path: &Path,
    project_dir: Option<&Path>,
    bucket: Option<RuleBucket>,
    rule: &str,
) -> anyhow::Result<bool> {
    edit_permission_rule(config_path, project_dir, bucket, rule, None, false)
}

fn edit_permission_rule(
    config_path: &Path,
    project_dir: Option<&Path>,
    bucket: Option<RuleBucket>,
    rule: &str,
    remembered_action: Option<&Action>,
    by_id: bool,
) -> anyhow::Result<bool> {
    let key = project_dir.map(project_key).transpose()?;
    edit(config_path, |doc| {
        let table = scope_table(doc, key.as_deref())?;
        let mut changed = false;
        for candidate in BUCKETS {
            if remembered_action.is_some() || bucket.is_some_and(|bucket| candidate != bucket) {
                continue;
            }
            if let Some(array) = table
                .get_mut(candidate.as_str())
                .and_then(Item::as_array_mut)
            {
                for index in (0..array.len()).rev() {
                    if array.get(index).and_then(toml_edit::Value::as_str) == Some(rule) {
                        array.remove(index);
                        changed = true;
                    }
                }
            }
        }
        if (!by_id || remembered_action.is_some())
            && bucket.is_none_or(|bucket| bucket == RuleBucket::Allow)
            && let Some(rules) = table.get_mut("remembered").and_then(rule_array_mut)
        {
            for index in (0..rules.len()).rev() {
                if rules
                    .get(index)
                    .is_some_and(|value| remembered_matches(value, rule, remembered_action))
                {
                    rules.remove(index);
                    changed = true;
                }
            }
        }
        Ok(changed)
    })
    .map(|(_, changed)| changed)
}

/// List global and Project rules in deterministic order.
pub(crate) fn list_permission_rules(
    config_path: &Path,
) -> anyhow::Result<Vec<StoredPermissionRule>> {
    let file = parse(&read(&path_for_config(config_path)?)?.1)?;
    let mut rules = Vec::new();
    let mut append =
        |key: Option<&str>, lists: [Vec<String>; 3], remembered: Vec<RememberedRule>| {
            let regular = BUCKETS
                .into_iter()
                .zip(lists)
                .flat_map(|(bucket, list)| list.into_iter().map(move |rule| (bucket, rule, None)));
            let remembered = remembered
                .into_iter()
                .map(|entry| (RuleBucket::Allow, entry.rule, Some(entry.action)));
            for (bucket, rule, remembered_action) in regular.chain(remembered) {
                let mut hash = Sha256::new();
                hash.update(key.unwrap_or_default());
                hash.update(b"\0");
                hash.update(bucket.as_str());
                hash.update(b"\0");
                hash.update(&rule);
                if let Some(action) = &remembered_action {
                    hash.update(b"\0remembered\0");
                    hash.update(action.as_str());
                }
                rules.push(StoredPermissionRule {
                    id: format!("{:x}", hash.finalize()),
                    scope: key.map_or(PermissionRuleScope::Global, |key| {
                        PermissionRuleScope::Project(key.into())
                    }),
                    bucket,
                    rule,
                    remembered_action,
                });
            }
        };
    append(None, [file.deny, file.ask, file.allow], file.remembered);
    for (key, entry) in file.projects {
        append(
            Some(&key),
            [entry.deny, entry.ask, entry.allow],
            entry.remembered,
        );
    }
    Ok(rules)
}

/// Set the fallback mode for the user or one Project root.
pub(crate) fn set_default_permission_mode(
    config_path: &Path,
    project_dir: Option<&Path>,
    mode: PermissionModel,
) -> anyhow::Result<()> {
    let key = project_dir.map(project_key).transpose()?;
    edit(config_path, |doc| {
        let table = scope_table(doc, key.as_deref())?;
        let mode = if mode == PermissionModel::Danger {
            PermissionModel::Bypass
        } else {
            mode
        };
        set_value(table, "default_mode", mode.as_str());
        Ok(true)
    })
    .map(|_| ())
}

/// List recorded trust decisions in canonical path order.
pub(crate) fn list_project_trusts(
    config_path: &Path,
) -> anyhow::Result<Vec<(PathBuf, ProjectTrust)>> {
    let file = parse(&read(&path_for_config(config_path)?)?.1)?;
    Ok(file
        .projects
        .into_iter()
        .filter_map(|(key, entry)| Some((key.into(), entry.trust?)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_one_permission_snapshots_match_legacy_decisions() -> anyhow::Result<()> {
        use hya_native_v3_wire::domain::SessionId;
        use hya_tool::{Invocation, Mode, PermissionPlane, PermissionRules};

        let root = tempfile::tempdir()?;
        let root = root.path().canonicalize()?;
        let roots = [root.clone()];
        for (trust, preset, mode, expected) in [
            (
                "limited",
                None,
                PermissionModel::Default,
                [Mode::Deny, Mode::Ask, Mode::Allow, Mode::Ask, Mode::Ask],
            ),
            (
                "all",
                Some("review"),
                PermissionModel::DontAsk,
                [Mode::Deny, Mode::Deny, Mode::Allow, Mode::Allow, Mode::Deny],
            ),
            (
                "none",
                Some("review"),
                PermissionModel::DontAsk,
                [Mode::Deny; 5],
            ),
        ] {
            let file = parse(&format!(
                r#"
schema_version = 1
deny = ['Bash(git push *)']
ask = ['Bash(git fetch *)']
allow = ['Bash(git status *)', 'Bash(git fetch *)']
[presets.review]
default_mode = 'dont_ask'
allow = ['Bash(git log *)']
[projects."{}"]
trust = '{trust}'
"#,
                root.display()
            ))?;
            let policy = compile_effective_policy(&file, preset, &roots, None)?;
            let (plane, _) = PermissionPlane::new(PermissionRules::default());
            let current = plane
                .with_policy(policy)
                .with_permission_workdir(root.clone())
                .for_session(SessionId::new())
                .compile_for_session(
                    &roots,
                    &[],
                    |mode| (0, mode, None),
                    |path| path.canonicalize().ok(),
                );
            let (_, snapshot) = current();
            assert_eq!(snapshot.invocation_model(), Some(mode));
            for (command, expected) in [
                "git push origin",
                "git fetch origin",
                "git status --short",
                "git log --oneline",
                "git diff",
            ]
            .into_iter()
            .zip(expected)
            {
                assert_eq!(
                    snapshot
                        .evaluate_invocation(&Invocation::command("bash", command))
                        .mode,
                    expected,
                    "{trust} / {preset:?} / {command}"
                );
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn alias_keys_share_trust_lookup_listing_and_mutation() -> anyhow::Result<()> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        let file = dir.path().join("permissions.toml");
        let project = dir.path().join("project");
        let child = project.join("child");
        fs::create_dir_all(&child)?;
        let alias = dir.path().join("alias");
        symlink(&project, &alias)?;
        fs::write(
            &file,
            format!(
                "schema_version = 1\n[projects.{}]\ntrust = 'none'\nallow = ['Tool(read)']\n[projects.{}]\ntrust = 'all'\n",
                serde_json::to_string(&alias)?,
                serde_json::to_string(&child)?
            ),
        )?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644))?;

        assert_eq!(
            inspect_project_trust(&config, &alias.join("child"))?.trust,
            Some(ProjectTrust::None)
        );
        let roots = [alias.join("child")];
        let policy = parse(&fs::read_to_string(&file)?)?;
        let overridden = roots_trust(&policy, &roots, Some(ProjectTrust::All));
        assert!(overridden.has_blocked);
        assert!(overridden.trusted_all_roots.is_empty());
        assert_eq!(
            list_project_trusts(&config)?[0],
            (project.canonicalize()?, ProjectTrust::None)
        );
        let rules = list_permission_rules(&config)?;
        assert_eq!(
            rules[0].scope,
            PermissionRuleScope::Project(project.canonicalize()?)
        );
        assert!(remove_permission_rule(
            &config,
            Some(&project),
            Some(RuleBucket::Allow),
            "Tool(read)"
        )?);
        assert!(list_permission_rules(&config)?.is_empty());
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        Ok(())
    }

    #[test]
    fn locked_edits_keep_comments_and_use_canonical_project_keys() -> anyhow::Result<()> {
        let _env = crate::app::test_env::StableEnvGuard::new();
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        let project = dir.path().join("project");
        fs::create_dir(&project)?;
        let path = config.with_file_name("permissions.toml");
        let original = "schema_version = 1\n\n# Keep this comment\nask = ['Bash(git push *)'] # Keep this too\n";
        fs::write(&path, original)?;
        assert!(add_permission_rule(
            &config,
            None,
            RuleBucket::Ask,
            "Bash(git status)"
        )?);
        assert!(!add_permission_rule(
            &config,
            None,
            RuleBucket::Ask,
            "Bash(git status)"
        )?);
        assert_eq!(
            set_project_trust(&config, &project.join("."), ProjectTrust::Limited)?,
            path
        );
        assert!(add_permission_rule(
            &config,
            Some(&project),
            RuleBucket::Deny,
            "Read(.env)"
        )?);
        let rules = list_permission_rules(&config)?;
        assert_eq!(rules.len(), 3);
        assert_eq!(
            rules[2].scope,
            PermissionRuleScope::Project(project.canonicalize()?)
        );
        assert!(remove_permission_rule(
            &config,
            None,
            None,
            "Bash(git status)"
        )?);
        let rendered = fs::read_to_string(&path)?;
        assert!(rendered.starts_with(original), "{rendered}");
        fs::create_dir(project.join(".hya"))?;
        fs::write(project.join(".hya/config.toml"), "invalid [[!")?;
        let snapshot = inspect_project_trust(&config, &project)?;
        assert_eq!(snapshot.trust, Some(ProjectTrust::Limited));
        assert_eq!(snapshot.detected_artifacts, [".hya/config.toml"]);
        assert_eq!(
            list_project_trusts(&config)?,
            [(project.canonicalize()?, ProjectTrust::Limited)]
        );
        assert!(add_permission_rule(&config, None, RuleBucket::Allow, "Bash(re:()").is_err());
        assert_eq!(fs::read_to_string(path)?, rendered);
        Ok(())
    }

    #[test]
    fn reload_keeps_last_valid_snapshot_and_uses_strictest_project_mode() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let path = dir.path().join("permissions.toml");
        let first_key = project_key(&first)?;
        let second_key = project_key(&second)?;
        fs::write(
            &path,
            format!(
                "schema_version = 1\ndefault_mode = 'danger'\ndeny = ['Bash(git push *)']\n\
                 [presets.review]\ndefault_mode = 'acceptEdits'\nallow = ['Bash(git push origin)']\n\
                 [projects.{first_key:?}]\ndefault_mode = 'plan'\n\
                 [projects.{second_key:?}]\ndefault_mode = 'dontAsk'\n"
            ),
        )?;
        let store = PermissionsStore::open(path.clone())?;
        let snapshot = store.snapshot();
        assert_eq!(snapshot.default_mode, PermissionModel::Bypass);
        let policy = compile_effective_policy(&snapshot, Some("review"), &[first, second], None)?;
        assert_eq!(policy.default_mode(), PermissionModel::DontAsk);
        let invocation = hya_tool::Invocation::command("bash", "git push origin");
        assert_eq!(
            policy.evaluate_invocation(&invocation, None).mode,
            hya_tool::Mode::Deny
        );
        fs::write(&path, "schema_version = 1\nallow = ['Bash(re:()']")?;
        assert!(store.reload_if_changed().is_err());
        assert!(Arc::ptr_eq(&snapshot, &store.snapshot()));
        fs::write(&path, "schema_version = 1\ndefault_mode = 'strict'")?;
        assert!(store.reload_if_changed()?);
        assert_eq!(store.snapshot().default_mode, PermissionModel::Strict);
        assert!(!store.reload_if_changed()?);
        Ok(())
    }

    #[test]
    fn inherited_permissions_file_resolves_relative_to_declaring_profile() -> anyhow::Result<()> {
        let _env = crate::app::test_env::StableEnvGuard::new();
        let dir = tempfile::tempdir()?;
        let config = dir.path().join("config.toml");
        let profiles = dir.path().join("profiles");
        fs::create_dir(&profiles)?;
        fs::write(
            &config,
            "schema_version = 3\nprofile = 'review'\npermissions_file = 'base.toml'",
        )?;
        fs::write(
            profiles.join("review.toml"),
            "extends = 'default'\npermission_preset = 'review'",
        )?;
        fs::write(
            profiles.join("default.toml"),
            "permissions_file = 'security/policy.toml'",
        )?;
        let report = super::super::load_existing_layers(&config, &[])?;
        assert_eq!(
            permissions_path_from_report(&config, &report),
            profiles.join("security/policy.toml")
        );
        Ok(())
    }

    #[test]
    fn multi_root_bypass_ignores_deny_uses_strictest_root() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let permissive = dir.path().join("permissive");
        let inherited = dir.path().join("inherited");
        let unlisted = dir.path().join("unlisted");
        let explicit_false = dir.path().join("explicit-false");
        let path = dir.path().join("permissions.toml");
        let permissive_key = project_key(&permissive)?;
        let inherited_key = project_key(&inherited)?;
        let explicit_false_key = project_key(&explicit_false)?;
        fs::write(
            &path,
            format!(
                "schema_version = 1\nbypass_ignores_deny = false\n\
                 [projects.{permissive_key:?}]\nbypass_ignores_deny = true\n\
                 [projects.{inherited_key:?}]\ntrust = 'all'\n\
                 [projects.{explicit_false_key:?}]\nbypass_ignores_deny = false\n"
            ),
        )?;
        let file = parse(&fs::read_to_string(&path)?)?;

        assert!(
            effective_permission_spec(&file, None, std::slice::from_ref(&permissive), None)?
                .bypass_ignores_deny
        );
        // A root inheriting global `false` wins over a sibling setting `true`.
        assert!(
            !effective_permission_spec(&file, None, &[permissive.clone(), inherited], None)?
                .bypass_ignores_deny
        );
        // A root absent from `projects` also inherits global `false`.
        assert!(
            !effective_permission_spec(&file, None, &[permissive.clone(), unlisted], None)?
                .bypass_ignores_deny
        );
        // Explicit `false` also wins over `true`.
        assert!(
            !effective_permission_spec(&file, None, &[permissive, explicit_false], None)?
                .bypass_ignores_deny
        );
        Ok(())
    }
}
