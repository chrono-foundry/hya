use std::{
    collections::BTreeSet,
    io::ErrorKind,
    os::unix::fs::MetadataExt as _,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use futures::future::BoxFuture;
pub use hya_native_v3_wire::domain::effects::{EffectClass, EffectSelector, Exclusivity};
use serde_json::Value;

use crate::tool::{
    ToolPermission,
    path::{PatchHeader, absolutize, patch_targets, resolve_file},
    project_scope::resolve_path,
};

pub type EffectsFn = Arc<dyn Fn(&Value, &Path) -> ToolCallEffects + Send + Sync>;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum ResourceKey {
    WorkspaceTree,
    Path(PathResource),
    Uri(String),
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PathResource {
    path: PathBuf,
    inode: Option<(u64, u64)>,
    subtree: bool,
}

impl PathResource {
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolCallEffects {
    pub effect_class: EffectClass,
    pub read_set: BTreeSet<ResourceKey>,
    pub write_set: BTreeSet<ResourceKey>,
    pub exclusivity: Exclusivity,
    pub barrier: bool,
}
pub struct Candidate<'a> {
    pub input: &'a Value,
    pub raw: Option<&'a str>,
}
pub struct ReportedEffects {
    pub class: EffectClass,
    pub exclusivity: Exclusivity,
    pub reads: Vec<String>,
    pub writes: Vec<String>,
}

pub trait EffectQuery: Send + Sync {
    fn query<'a>(
        &'a self,
        wd: &'a Path,
        c: &'a [Candidate<'a>],
    ) -> BoxFuture<'a, Result<Vec<ReportedEffects>, crate::tool::ToolError>>;
}

impl ResourceKey {
    pub fn for_path(wd: &Path, path: &str) -> Option<Self> {
        if path.is_empty() || path.contains("://") {
            return None;
        }
        let path = resolve_path(&resolve_file(&absolutize(wd), path)).ok()?;
        let (inode, subtree) = match path.metadata() {
            Ok(m) => (Some((m.dev(), m.ino())), m.is_dir()),
            Err(e) if e.kind() == ErrorKind::NotFound => (None, false),
            Err(_) => return None,
        };
        Some(Self::Path(PathResource {
            path,
            inode,
            subtree,
        }))
    }
    pub fn for_target(wd: &Path, t: &str) -> Option<Self> {
        if let Some((s, r)) = t.split_once("://") {
            return (!s.is_empty() && !r.is_empty()).then(|| Self::Uri(t.into()));
        }
        Self::for_path(wd, t)
    }
    pub fn covers_file(&self, target: &Self) -> bool {
        matches!((self, target), (Self::Path(r), Self::Path(f)) if r.path == f.path || (r.subtree && f.path.starts_with(&r.path)))
    }
    pub fn overlaps(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Path(l), Self::Path(r)) => {
                l.path == r.path
                    || (l.inode.is_some() && l.inode == r.inode)
                    || ((l.subtree || l.inode.is_none()) && r.path.starts_with(&l.path))
                    || ((r.subtree || r.inode.is_none()) && l.path.starts_with(&r.path))
            }
            (Self::WorkspaceTree, Self::Path(_) | Self::WorkspaceTree)
            | (Self::Path(_), Self::WorkspaceTree) => true,
            (Self::Uri(l), Self::Uri(r)) => l == r,
            _ => false,
        }
    }
}

impl ToolCallEffects {
    pub fn new(effect_class: EffectClass, exclusivity: Exclusivity) -> Self {
        let barrier = effect_class == EffectClass::SessionControl;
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
    pub fn read_only() -> Self {
        Self::new(EffectClass::ReadOnly, Exclusivity::Concurrent)
    }
    pub fn for_permission(p: ToolPermission) -> Self {
        match p {
            ToolPermission::ReadOnly => Self::read_only(),
            ToolPermission::Task => Self::new(EffectClass::SessionControl, Exclusivity::Exclusive),
            ToolPermission::Mcp => Self::new(EffectClass::NetworkExternal, Exclusivity::Exclusive),
            ToolPermission::Tool | ToolPermission::Command => {
                Self::new(EffectClass::ProcessExec, Exclusivity::Exclusive)
            }
        }
    }
    pub fn conflicts_with(&self, o: &Self) -> bool {
        let hit = |a: &BTreeSet<ResourceKey>, b: &BTreeSet<ResourceKey>| {
            a.iter().any(|x| b.iter().any(|y| x.overlaps(y)))
        };
        self.barrier
            || o.barrier
            || self.exclusivity == Exclusivity::Exclusive
            || o.exclusivity == Exclusivity::Exclusive
            || hit(&self.write_set, &o.read_set)
            || hit(&self.write_set, &o.write_set)
            || hit(&o.write_set, &self.read_set)
    }
    pub fn from_selector(sel: &EffectSelector, input: &Value, wd: &Path) -> Self {
        let excl = match (sel.exclusivity, sel.effect_class) {
            (Some(Exclusivity::Exclusive), _) => Exclusivity::Exclusive,
            (_, EffectClass::ReadOnly) if sel.write_set.is_empty() => Exclusivity::Concurrent,
            (_, EffectClass::WorkspaceWrite) if !sel.write_set.is_empty() => {
                Exclusivity::Concurrent
            }
            _ => Exclusivity::Exclusive,
        };
        let mut eff = Self::new(sel.effect_class, excl);
        for (set, r, w) in [(&sel.read_set, true, false), (&sel.write_set, false, true)] {
            for p in set {
                eff = eff.with_path(wd, input.pointer(p).and_then(Value::as_str), r, w);
            }
        }
        eff
    }
    pub fn with_path(mut self, wd: &Path, path: Option<&str>, read: bool, write: bool) -> Self {
        match path.and_then(|p| ResourceKey::for_path(wd, p)) {
            Some(k) => {
                if read {
                    self.read_set.insert(k.clone());
                }
                if write {
                    self.write_set.insert(k);
                }
            }
            None => self.exclusivity = Exclusivity::Exclusive,
        }
        self
    }
}

pub fn apply_patch_effects(input: &Value, wd: &Path) -> ToolCallEffects {
    let mut eff = ToolCallEffects::new(EffectClass::WorkspaceWrite, Exclusivity::Concurrent);
    let Some(targets) = patch_targets(input) else {
        eff.exclusivity = Exclusivity::Exclusive;
        return eff;
    };
    for (kind, path) in targets {
        let p = Path::new(path);
        let valid = p.components().any(|c| matches!(c, Component::Normal(_)))
            && !p.components().any(|c| c == Component::ParentDir);
        let reads = matches!(kind, PatchHeader::Update | PatchHeader::Delete);
        eff = eff.with_path(wd, valid.then_some(path), reads, true);
        if reads && wd.join(path).is_symlink() {
            eff.exclusivity = Exclusivity::Exclusive;
        }
    }
    eff
}

pub fn grep_effects(input: &Value, wd: &Path) -> ToolCallEffects {
    let mut eff = ToolCallEffects::read_only();
    match input
        .get("path")
        .map_or(Some("."), Value::as_str)
        .and_then(|p| ResourceKey::for_path(wd, p))
    {
        Some(ResourceKey::Path(p)) if p.subtree => {
            eff.read_set.insert(ResourceKey::WorkspaceTree);
        }
        Some(k) => {
            eff.read_set.insert(k);
        }
        None => eff.exclusivity = Exclusivity::Exclusive,
    }
    eff
}

impl ReportedEffects {
    pub fn resolve(&self, wd: &Path) -> ToolCallEffects {
        let mut eff = ToolCallEffects::new(self.class, self.exclusivity);
        for (targets, read) in [(&self.reads, true), (&self.writes, false)] {
            for t in targets {
                match ResourceKey::for_target(wd, t) {
                    Some(k) if read => {
                        eff.read_set.insert(k);
                    }
                    Some(k) => {
                        eff.write_set.insert(k);
                    }
                    None => eff.exclusivity = Exclusivity::Exclusive,
                }
            }
        }
        eff
    }
}
