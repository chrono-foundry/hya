//! Host-only scheduling metadata. Effect declarations never grant permission.

use std::collections::BTreeSet;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ToolPermission;
use crate::path::{PatchHeader, absolutize, patch_targets, resolve_file};
use crate::project_scope::resolve_path;

/// Semantic class of a call's effects.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectClass {
    /// Reads without mutating workspace or session state.
    ReadOnly,
    /// Writes files in the workspace.
    WorkspaceWrite,
    /// Runs a program with effects that may extend beyond the workspace.
    ProcessExec,
    /// Communicates with an external service.
    NetworkExternal,
    /// Changes session or turn state.
    SessionControl,
    /// Performs a change that cannot be undone by the host.
    Irreversible,
}

/// Whether a call may overlap other calls with disjoint effects.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Exclusivity {
    /// May overlap calls with compatible resource access.
    Concurrent,
    /// Requires exclusive execution.
    Exclusive,
}

/// A canonical file, directory subtree, or missing path. Inode identity
/// links hard aliases, while the path identifies ancestor/descendant conflicts.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ResourceKey {
    /// Conservative recursive read covering every file target. A hardlink
    /// or an ignore file can affect a search from outside its search root.
    WorkspaceTree,
    /// A canonical filesystem target.
    Path(PathResource),
    /// Bundle-resolved URI resource, keyed by its canonical URI.
    Uri(String),
}

/// Canonical path and inode information used when comparing file targets.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PathResource {
    path: PathBuf,
    inode: Option<(u64, u64)>,
    subtree: bool,
}

impl ResourceKey {
    /// Resolve a filesystem selector using the standard tools' lexical rules.
    /// Existing directories cover their subtree. URI dispatch is unbounded.
    #[must_use]
    pub fn for_path(workdir: &Path, path: &str) -> Option<Self> {
        if path.is_empty() || path.contains("://") {
            return None;
        }
        let path = resolve_path(&resolve_file(&absolutize(workdir), path)).ok()?;
        let (inode, subtree) = match path.metadata() {
            Ok(metadata) => (Some((metadata.dev(), metadata.ino())), metadata.is_dir()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (None, false),
            Err(_) => return None,
        };
        Some(Self::Path(PathResource {
            path,
            inode,
            subtree,
        }))
    }

    /// Resolve a file or use the supplied canonical URI as an exact key.
    pub fn for_target(workdir: &Path, target: &str) -> Option<Self> {
        if let Some((scheme, rest)) = target.split_once("://") {
            return (!scheme.is_empty() && !rest.is_empty()).then(|| Self::Uri(target.to_owned()));
        }
        Self::for_path(workdir, target)
    }

    /// Whether this reservation covers the file at the target's canonical path.
    pub fn covers_file(&self, target: &Self) -> bool {
        match (self, target) {
            (Self::Path(root), Self::Path(file)) => {
                root.path == file.path || (root.subtree && file.path.starts_with(&root.path))
            }
            _ => false,
        }
    }

    /// Whether two resources can name the same file or interfere by changing
    /// the directory structure needed to reach it.
    #[must_use]
    pub fn overlaps(&self, other: &Self) -> bool {
        let (Self::Path(left), Self::Path(right)) = (self, other) else {
            return match (self, other) {
                (Self::WorkspaceTree, Self::Path(_) | Self::WorkspaceTree)
                | (Self::Path(_), Self::WorkspaceTree) => true,
                (Self::Uri(left), Self::Uri(right)) => left == right,
                _ => false,
            };
        };
        left.path == right.path
            || (left.inode.is_some() && left.inode == right.inode)
            || ((left.subtree || left.inode.is_none()) && right.path.starts_with(&left.path))
            || ((right.subtree || right.inode.is_none()) && left.path.starts_with(&right.path))
    }
}

/// Synchronously computed from the effective arguments and bound workdir.
pub type EffectsFn = Arc<dyn Fn(&Value, &Path) -> ToolCallEffects + Send + Sync>;

/// The read/write footprint and ordering requirements of one invocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCallEffects {
    /// Semantic effect class.
    pub effect_class: EffectClass,
    /// Filesystem resources read by the call.
    pub read_set: BTreeSet<ResourceKey>,
    /// Filesystem resources written by the call.
    pub write_set: BTreeSet<ResourceKey>,
    /// Whether the footprint permits concurrent execution.
    pub exclusivity: Exclusivity,
    /// Session- or turn-mutating call that must retain step order.
    pub barrier: bool,
}

impl ToolCallEffects {
    /// Create an empty footprint with the given class and exclusivity.
    #[must_use]
    pub fn new(effect_class: EffectClass, exclusivity: Exclusivity) -> Self {
        let barrier = matches!(effect_class, EffectClass::SessionControl);
        Self {
            effect_class,
            read_set: BTreeSet::new(),
            write_set: BTreeSet::new(),
            exclusivity: if barrier || effect_class == EffectClass::Irreversible {
                Exclusivity::Exclusive
            } else {
                exclusivity
            },
            barrier,
        }
    }

    /// Create a concurrent read declaration with no filesystem targets.
    #[must_use]
    pub fn read_only() -> Self {
        Self::new(EffectClass::ReadOnly, Exclusivity::Concurrent)
    }

    /// Supply conservative effects for an unannotated tool.
    #[must_use]
    pub fn for_permission(permission: ToolPermission) -> Self {
        match permission {
            ToolPermission::ReadOnly => Self::read_only(),
            ToolPermission::Task => Self::new(EffectClass::SessionControl, Exclusivity::Exclusive),
            ToolPermission::Mcp => Self::new(EffectClass::NetworkExternal, Exclusivity::Exclusive),
            ToolPermission::Tool | ToolPermission::Command => {
                Self::new(EffectClass::ProcessExec, Exclusivity::Exclusive)
            }
        }
    }

    /// Whether these calls require serialization. Read footprints may overlap.
    #[must_use]
    pub fn conflicts_with(&self, other: &Self) -> bool {
        self.barrier
            || other.barrier
            || self.exclusivity == Exclusivity::Exclusive
            || other.exclusivity == Exclusivity::Exclusive
            || self.write_set.iter().any(|write| {
                other
                    .read_set
                    .iter()
                    .chain(&other.write_set)
                    .any(|key| write.overlaps(key))
            })
            || other
                .write_set
                .iter()
                .any(|write| self.read_set.iter().any(|read| write.overlaps(read)))
    }

    /// Add a bounded target. A missing or unresolvable selector requires
    /// exclusive execution.
    #[must_use]
    pub fn with_path(
        mut self,
        workdir: &Path,
        path: Option<&str>,
        read: bool,
        write: bool,
    ) -> Self {
        if let Some(key) = path.and_then(|path| ResourceKey::for_path(workdir, path)) {
            if read {
                self.read_set.insert(key.clone());
            }
            if write {
                self.write_set.insert(key);
            }
        } else {
            self.exclusivity = Exclusivity::Exclusive;
        }
        self
    }
}

/// Declarative effects for a contributed tool. Selectors are JSON pointers
/// into the call input, each selecting a single filesystem path string.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EffectSelector {
    /// Semantic effect class.
    pub effect_class: EffectClass,
    /// An explicit ordering requirement, subject to the class's safety floor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusivity: Option<Exclusivity>,
    /// JSON pointers selecting paths the tool reads.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read_set: Vec<String>,
    /// JSON pointers selecting paths the tool writes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub write_set: Vec<String>,
}

impl EffectSelector {
    /// Evaluate selectors against the effective input and workspace.
    #[must_use]
    pub fn resolve(&self, input: &Value, workdir: &Path) -> ToolCallEffects {
        let exclusivity = match self.effect_class {
            EffectClass::ReadOnly if self.write_set.is_empty() => Exclusivity::Concurrent,
            EffectClass::WorkspaceWrite if !self.write_set.is_empty() => Exclusivity::Concurrent,
            _ => Exclusivity::Exclusive,
        };
        let exclusivity = if self.exclusivity == Some(Exclusivity::Exclusive) {
            Exclusivity::Exclusive
        } else {
            exclusivity
        };
        let mut effects = ToolCallEffects::new(self.effect_class, exclusivity);
        for pointer in &self.read_set {
            effects = effects.with_path(
                workdir,
                input.pointer(pointer).and_then(Value::as_str),
                true,
                false,
            );
        }
        for pointer in &self.write_set {
            effects = effects.with_path(
                workdir,
                input.pointer(pointer).and_then(Value::as_str),
                false,
                true,
            );
        }
        effects
    }
}

/// Classify the ABI v2 coding bundle's multi-file patch operation.
#[must_use]
pub fn apply_patch_effects(input: &Value, workdir: &Path) -> ToolCallEffects {
    let mut effects = ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent);
    let Some(targets) = patch_targets(input) else {
        effects.exclusivity = Exclusivity::Exclusive;
        return effects;
    };
    for (kind, path) in targets {
        let components = Path::new(path).components();
        let valid = components
            .clone()
            .any(|part| matches!(part, Component::Normal(_)))
            && !components.clone().any(|part| part == Component::ParentDir);
        let reads_source = matches!(kind, PatchHeader::Update | PatchHeader::Delete);
        effects = effects.with_path(workdir, valid.then_some(path), reads_source, true);
        // A move or delete can unlink a leaf symlink as well as access its target.
        if reads_source && workdir.join(path).is_symlink() {
            effects.exclusivity = Exclusivity::Exclusive;
        }
    }
    effects
}

/// Compute the filesystem effects of a grep call. Recursive searches can
/// observe writes outside the scan root through aliases and ignore rules.
#[must_use]
pub fn grep_effects(input: &Value, workdir: &Path) -> ToolCallEffects {
    let mut effects = ToolCallEffects::read_only();
    match input
        .get("path")
        .map_or(Some("."), Value::as_str)
        .and_then(|path| ResourceKey::for_path(workdir, path))
    {
        Some(ResourceKey::Path(path)) if path.subtree => {
            effects.read_set.insert(ResourceKey::WorkspaceTree);
        }
        Some(key) => {
            effects.read_set.insert(key);
        }
        None => effects.exclusivity = Exclusivity::Exclusive,
    }
    effects
}

/// One argument set as seen by a native effects query.
pub struct Candidate<'a> {
    /// Effective, validated host arguments.
    pub input: &'a Value,
    /// Original UTF-8 JSON when the arguments were preserved.
    pub raw: Option<&'a str>,
}

/// Paths and URI keys reported by a native tool before dispatch.
pub struct ReportedEffects {
    /// Classification of the invocation.
    pub class: EffectClass,
    /// Requested execution ordering.
    pub exclusivity: Exclusivity,
    /// Targets read by the tool.
    pub reads: Vec<String>,
    /// Targets changed by the tool.
    pub writes: Vec<String>,
}

impl ReportedEffects {
    /// Resolve file identities at each scheduling epoch.
    pub fn resolve(&self, workdir: &Path) -> ToolCallEffects {
        let mut effects = ToolCallEffects::new(self.class, self.exclusivity);
        for (targets, read) in [(&self.reads, true), (&self.writes, false)] {
            for target in targets {
                if let Some(key) = ResourceKey::for_target(workdir, target) {
                    if read {
                        effects.read_set.insert(key);
                    } else {
                        effects.write_set.insert(key);
                    }
                } else {
                    effects.exclusivity = Exclusivity::Exclusive;
                }
            }
        }
        effects
    }
}

/// Optional host-only query attached to a native registration.
#[async_trait::async_trait]
pub trait EffectQuery: Send + Sync {
    /// Compute footprints in candidate order without executing the calls.
    async fn query(
        &self,
        workdir: &Path,
        candidates: &[Candidate<'_>],
    ) -> Result<Vec<ReportedEffects>, crate::ToolError>;
}
