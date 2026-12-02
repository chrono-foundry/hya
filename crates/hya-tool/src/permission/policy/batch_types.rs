//! Host-only batch authorization contract.

use std::path::{Path, PathBuf};

use hya_proto::ToolCallId;
use smallvec::SmallVec;

use crate::{Action, ExactSubject, Invocation, Mode, PermissionError, Resource, ToolPermission};

/// Static effect of a tool for the step.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EffectClass {
    ReadOnly,
    WorkspaceWrite,
    ProcessExec,
    NetworkExternal,
    SessionControl,
    Irreversible,
}

/// One approval identity. Compare keys by equality, including the private
/// pattern kind which distinguishes a normalized shell prefix from exact text.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct ApprovalGroupKey {
    pub tool: String,
    pub pattern: String,
    pub(crate) shell_prefix: bool,
    pub(crate) operation: Option<String>,
    pub(crate) directory: Option<std::ffi::OsString>,
}

/// Requests sharing one approval identity, in order of first occurrence.
pub struct ApprovalGroup {
    pub key: ApprovalGroupKey,
    pub effect: EffectClass,
    pub members: Vec<ToolCallId>,
    pub samples: Vec<(Action, Resource)>,
}

/// One snapshot generation and its model-order outcome partitions.
pub struct BatchDecision {
    pub generation: u64,
    pub allowed: Vec<(ToolCallId, CallApproval)>,
    /// First deny and the ordered checks for serial enforcement.
    pub denied: Vec<(ToolCallId, PermissionError, CallApproval)>,
    pub needs_approval: Vec<PendingApproval>,
    pub groups: Vec<ApprovalGroup>,
}

/// A call that needs approval for every listed group.
pub struct PendingApproval {
    pub call: ToolCallId,
    pub groups: SmallVec<[ApprovalGroupKey; 2]>,
    pub approval: CallApproval,
}

/// A tool invocation built from the input after all pre-decision hooks.
pub struct BatchInvocation<'a> {
    pub call: ToolCallId,
    pub invocation: &'a Invocation,
    pub tool: &'a str,
    pub permission: ToolPermission,
    pub own_call: bool,
    /// Rewritten arguments, used for patch targets.
    pub input: Option<&'a serde_json::Value>,
}

/// Decisions for the concrete capability checks of one call.
pub struct CallApproval(pub(crate) SmallVec<[Check; 2]>);

/// Concrete capabilities accepted by the user or a hook in this call.
#[derive(Default)]
pub struct CallConsent(pub(crate) SmallVec<[Check; 2]>);

pub(crate) struct Check {
    pub(crate) action: Action,
    pub(crate) resource: Resource,
    pub(crate) mode: Mode,
    pub(crate) resolved_path: Option<PathBuf>,
}

/// The immutable session policy pinned for a tool step.
pub trait BatchSnapshot: Send + Sync {
    fn generation(&self) -> u64;
    fn mode(&self) -> crate::PermissionModel;
    /// Resolve all raw paths once using the snapshot's Project scope.
    fn resolve_step(&self, calls: &[BatchInvocation<'_>], workdir: &Path) -> ResolvedStep;
    /// Classify resolved calls without filesystem access.
    fn batch_decide(&self, step: ResolvedStep) -> BatchDecision;
}

pub(crate) struct Subject {
    pub(crate) action: Action,
    pub(crate) target: Target,
}

pub(crate) enum Target {
    Shell(ShellCommand),
    Paths {
        spellings: Vec<(bool, String)>,
        canonical: Result<PathBuf, crate::project_scope::Unresolved>,
    },
    Text(String),
    Url {
        raw: String,
        host: Option<String>,
    },
    Directory {
        lexical: PathBuf,
        canonical: Option<PathBuf>,
    },
    Unspecified,
}

pub(crate) struct ShellCommand {
    pub(crate) full: String,
    pub(crate) units: Vec<String>,
    pub(crate) inner_units: Vec<String>,
    pub(crate) requires_explicit_allow: bool,
}

/// Pre-resolved inputs, including both lexical and canonical path spellings.
pub(crate) struct ResolvedSubject {
    pub(crate) subjects: Vec<Subject>,
    pub(crate) action: Action,
    pub(crate) resource: Resource,
    pub(crate) exact: Option<ExactSubject>,
    pub(crate) read_only: bool,
    pub(crate) file_edit: bool,
    pub(crate) own_call: bool,
    pub(crate) resource_check: bool,
}

/// Resolved model-order step. Constructed by a snapshot's path resolver.
pub struct ResolvedStep(pub(crate) Vec<ResolvedCall>);

pub(crate) struct ResolvedCall {
    pub(crate) call: ToolCallId,
    pub(crate) tool: Option<String>,
    pub(crate) effect: EffectClass,
    pub(crate) primary: ResolvedSubject,
    pub(crate) external: Option<Box<ResolvedSubject>>,
    pub(crate) bridge: Option<Box<ResolvedSubject>>,
    pub(crate) directory: Option<PathBuf>,
    pub(crate) resolved_path: Option<PathBuf>,
    pub(crate) additional: Vec<ResolvedCall>,
}
