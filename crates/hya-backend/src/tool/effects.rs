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
        self.is_global_barrier()
            || o.is_global_barrier()
            || ((self.exclusivity == Exclusivity::Exclusive
                || o.exclusivity == Exclusivity::Exclusive)
                && self.exclusivity_applies_to(o))
            || self.resource_conflicts_with(o)
    }
    pub(crate) fn is_global_barrier(&self) -> bool {
        self.barrier
            || matches!(
                self.effect_class,
                EffectClass::SessionControl | EffectClass::Irreversible
            )
    }
    pub(crate) fn is_network_only(&self) -> bool {
        self.effect_class == EffectClass::NetworkExternal
            && self.write_set.is_empty()
            && !self.barrier
    }
    pub(crate) fn exclusivity_applies_to(&self, o: &Self) -> bool {
        self.effect_class == o.effect_class || !(self.is_network_only() || o.is_network_only())
    }
    pub(crate) fn resource_conflicts_with(&self, o: &Self) -> bool {
        let hit = |a: &BTreeSet<ResourceKey>, b: &BTreeSet<ResourceKey>| {
            a.iter().any(|x| b.iter().any(|y| x.overlaps(y)))
        };
        hit(&self.write_set, &o.read_set)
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

/// Recognizes literal simple commands and pipelines, assuming standard utilities
/// and the host's trusted shell environment and utility configuration.
pub(crate) fn is_read_only_shell_command(cmd: &str) -> bool {
    let mut chars = cmd.chars().peekable();
    let mut words = Vec::new();
    let mut word = None::<String>;
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '|' => {
                words.extend(word.take());
                if c == '|' {
                    if !read_only_shell_stage(&words) {
                        return false;
                    }
                    words.clear();
                }
            }
            '\'' | '"' => {
                let word = word.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some(end) if end == c => break,
                        Some(ch)
                            if !ch.is_control()
                                && (c == '\'' || !matches!(ch, '$' | '`' | '\\')) =>
                        {
                            word.push(ch);
                        }
                        _ => return false,
                    }
                }
            }
            '[' | ']'
                if word.is_none() && chars.peek().is_none_or(|c| matches!(c, ' ' | '\t' | '|')) =>
            {
                word = Some(c.to_string());
            }
            '<' | '>' | '$' | '`' | '\\' | '&' | ';' | '(' | ')' | '{' | '}' | '*' | '?' | '['
            | ']' | '!' | '#' | '~' => return false,
            c if c.is_control() => return false,
            _ => word.get_or_insert_with(String::new).push(c),
        }
    }
    words.extend(word);
    read_only_shell_stage(&words)
}

fn read_only_shell_stage(words: &[String]) -> bool {
    let Some((program, args)) = words.split_first() else {
        return false;
    };
    match program.as_str() {
        "ls" | "cat" | "head" | "tail" | "wc" | "pwd" | "echo" | "stat" | "which" | "uname"
        | "printenv" | "id" | "whoami" | "true" | "false" | "grep" | "egrep" | "fgrep" | "cut"
        | "tr" | "diff" | "readlink" | "realpath" | "basename" | "dirname" | "test" | "[" => true,
        "env" => args.is_empty(),
        "printf" => args.first().is_none_or(|arg| !arg.starts_with("-v")),
        "date" => args
            .iter()
            .all(|arg| arg.starts_with('+') || matches!(arg.as_str(), "-u" | "--utc")),
        // uniq takes an optional output filename as its second operand.
        "uniq" => {
            let (flags, operands) = args.split_at(
                args.iter()
                    .take_while(|arg| arg.starts_with('-') && !matches!(arg.as_str(), "-" | "--"))
                    .count(),
            );
            let operands = match operands {
                [end, rest @ ..] if end == "--" => rest,
                _ => operands,
            };
            operands.len() <= 1
                && shell_read_flags(flags, "-c -d -u -i -z --count --repeated --unique")
        }
        "sort" => shell_read_flags(
            args,
            "-b -d -f -g -h -i -M -n -r -u -V -z --reverse --unique --numeric-sort --version-sort",
        ),
        "file" => shell_read_flags(args, "-b -h -i -L --mime --mime-type --brief"),
        "tree" => shell_read_flags(args, "-a -d -f -L -I -P --gitignore"),
        "rg" => shell_read_flags(
            args,
            "-n -i -S -F -w -l -c -e -g -A -B -C -m --line-number --files --hidden --no-ignore --fixed-strings --glob",
        ),
        "find" => shell_read_flags(
            args,
            "-H -L -P -name -iname -path -ipath -type -maxdepth -mindepth -size -mtime -mmin -empty -print -print0 -prune -o -a -not",
        ),
        "awk" => {
            let args = match args.first().map(String::as_str) {
                Some("-F") if args.len() >= 2 => &args[2..],
                Some(arg) if arg.starts_with("-F") => &args[1..],
                _ => args,
            };
            args.split_first().is_some_and(|(program, files)| {
                !program.starts_with('-')
                    && !program.contains(['<', '>', '|', '@', '\\'])
                    && !program.contains("system")
                    && !program.contains("getline")
                    && files.iter().all(|f| !f.starts_with('-') || f == "-")
            })
        }
        "git" => read_only_git(args),
        _ => false,
    }
}

fn shell_read_flags(args: &[String], allowed: &str) -> bool {
    args.iter().all(|arg| {
        !arg.starts_with('-')
            || arg == "-"
            || arg == "--"
            || allowed.split_ascii_whitespace().any(|flag| flag == arg)
    })
}

fn read_only_git(args: &[String]) -> bool {
    let (global, command) = args.split_at(
        args.iter()
            .take_while(|arg| matches!(arg.as_str(), "--no-pager" | "--no-optional-locks"))
            .count(),
    );
    let Some((subcommand, options)) = command.split_first() else {
        return false;
    };
    let no_optional_locks = global.iter().any(|arg| arg == "--no-optional-locks");
    let flags = match subcommand.as_str() {
        // Plain status and working-tree diff can write out a refreshed index.
        "status" if no_optional_locks => {
            "-s -b -sb -uno -z --short --branch --porcelain --porcelain=v1 --porcelain=v2 --untracked-files=no --no-renames"
        }
        "diff"
            if no_optional_locks
                && matches!(options, [ext, conv, ..] if ext == "--no-ext-diff" && conv == "--no-textconv") =>
        {
            "--no-ext-diff --no-textconv --stat --name-only --name-status --cached --staged --no-index"
        }
        "log" => "-1 -n --oneline --no-patch --graph --decorate --all",
        "show" if options.first().is_some_and(|arg| arg == "--no-patch") => "--no-patch --oneline",
        "rev-parse" => {
            "--verify --short --show-toplevel --show-prefix --git-dir --is-inside-work-tree"
        }
        "ls-files" => "-z -c -o -m -d -s --cached --others --exclude-standard",
        "blame" if options.first().is_some_and(|arg| arg == "--no-textconv") => {
            "--no-textconv -w -L --line-porcelain"
        }
        "grep" => "-n -i -l -c -w -F -E -e --cached",
        "describe" => "--tags --always --all --exact-match --long",
        "branch" if options.first().is_some_and(|arg| arg == "--list") => "--list -a -r -v -vv",
        "tag"
            if options
                .first()
                .is_some_and(|arg| matches!(arg.as_str(), "-l" | "--list")) =>
        {
            "-l --list"
        }
        _ => return false,
    };
    shell_read_flags(options, flags)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_literal_shell_reads() {
        for cmd in [
            "pwd",
            "ls -la | head -n 3",
            "cat 'a file' | rg -n 'a|b' | sort -u | uniq -c",
            "printf '%s\\n' 'literal > $(text) && `text`'",
            "echo \"a;b\"",
            "find . -maxdepth 2 -type f -name '*.rs' -print0",
            "awk -F: '{print $1}' file",
            "git --no-optional-locks status --short",
            "git --no-optional-locks diff --no-ext-diff --no-textconv --stat",
            "git log --oneline -1",
            "git show --no-patch HEAD",
            "git rev-parse --show-toplevel",
            "git branch --list",
            "git ls-files",
            "git blame --no-textconv file",
            "git grep -n pattern",
            "git describe --tags",
            "git tag -l 'v*'",
            "[ -f file ]",
            "env",
            "date -u +%F",
        ] {
            assert!(is_read_only_shell_command(cmd), "{cmd}");
        }
    }

    #[test]
    fn rejects_shell_syntax_and_options_that_can_change_state() {
        for cmd in [
            "",
            "  ",
            "echo > file",
            "echo >> file",
            "echo >| file",
            "cat <> file",
            "cat <<EOF",
            "cat <(touch file)",
            "echo $(touch file)",
            "echo \"$(touch file)\"",
            "echo `touch file`",
            "echo \"$USER\"",
            "(echo hello)",
            "echo hello && touch file",
            "echo hello || touch file",
            "echo hello; touch file",
            "echo hello\ntouch file",
            "echo hello &",
            "echo hello | tee file",
            "echo hello |",
            "echo hello || pwd",
            "echo hello # comment",
            "ls *.rs",
            "ls a{b,c}",
            "cat 'unterminated",
            "./ls",
            "X=y ls",
            "env FOO=x touch file",
            "printf '-v' variable value",
            "date -s tomorrow",
            "date 12061200",
            "file -C",
            "sort -ro file",
            "sort --output=file",
            "sort --compress-program=cmd",
            "uniq infile outfile",
            "uniq -- -c outfile",
            "tree -o outfile",
            "rg --pre cmd",
            "rg --hostname-bin=cmd",
            "find . '-de'lete",
            "find . -exec tool '{}' ';'",
            "find . -execdir tool '{}' '+'",
            "find . -ok tool '{}' ';'",
            "find . -okdir tool '{}' ';'",
            "find . -fprint file",
            "awk 'BEGIN {system(\"touch file\")}'",
            "awk 'BEGIN {getline < \"file\"}'",
            "awk '{print > \"file\"}'",
            "awk '@load \"ext\"'",
            "awk '{print | \"cat\"}' notes.txt",
            "awk 'BEGIN{print \"x\" |& \"cat\"}'",
            "awk -f script",
            "sed -i 's/a/b/' file",
            "sed -n 'w file'",
            "git status",
            "git diff --no-index a b",
            "git --no-optional-locks diff --no-ext-diff --no-textconv --output=file",
            "git --no-optional-locks diff --no-ext-diff --no-textconv --ext-diff",
            "git commit",
            "git checkout main",
            "git -c core.fsmonitor=tool status",
            "git branch topic",
            "git branch --list -D topic",
            "git tag -l -d v1",
            "git tag v1",
            "git grep --open-files-in-pager=tool pattern",
            "git log --output=file",
            "git describe --dirty",
        ] {
            assert!(!is_read_only_shell_command(cmd), "{cmd}");
        }
    }

    #[test]
    fn network_only_exclusivity_leaves_local_tools_eligible_for_same_wave() {
        let network = ToolCallEffects::for_permission(ToolPermission::Mcp);
        for local in [
            ToolCallEffects::read_only(),
            ToolCallEffects::for_permission(ToolPermission::Command),
        ] {
            assert!(!network.conflicts_with(&local));
            assert!(!local.conflicts_with(&network));
        }
        assert!(network.conflicts_with(&network));
        assert!(network.conflicts_with(&ToolCallEffects::for_permission(ToolPermission::Task)));
    }
}
