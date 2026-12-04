//! Tool plane for the hya agent runtime.
//!
//! This crate owns everything the model calls as a **tool** and the **permission**
//! checks that gate those calls:
//!
//! - **[`Tool`] trait and registry** — name, JSON schema, and async `execute`;
//!   builtin registration, aliases, and an immutable snapshot for an admitted turn
//!   ([`tool`]).
//! - **Permission state machine** — invocation-level policies plus resource-level
//!   allow/ask/deny rules, remembered grants, optional interceptors, and user-ask
//!   channels ([`permission`]).
//! - **Runtime planes** — single-agent core planes (`permission`, `interaction`,
//!   `skills`, `artifacts`, `schemas`, `nested`) plus extensible domain planes
//!   attached via [`ExtensionPlanes`] on [`ToolCtx`].
//! - **Native bundle ABI** — shared by the host loader and the first-party
//!   tool families that ship lockstep dynamic libraries.
//!
//! Tool authors implement [`Tool`] and register with [`ToolRegistry`]. Security
//! reviewers should start with [`PermissionPlane`], [`Action`], and
//! [`Resource`]. Downstream crates (`hya-engine`, `hya-app`) wire planes and run
//! tools; this crate stays free of the session engine.

mod agents;
/// Wall-clock budget and staged notices for a headless run.
pub mod deadline;
/// TypeScript declarations of tools for Code Mode scripts.
pub mod declaration;
/// Host-only per-invocation scheduling metadata.
pub mod effects;
/// Internal resource URLs (`artifact://`, `skill://`, `local://`) for
/// agent-owned payloads. Ordinary filesystem paths are unaffected.
pub mod handle;
/// Declarative matchers for host tool hooks.
pub mod hook_matcher;
/// Human interaction channel for structured questions and free-text asks.
pub mod interaction;
/// Namespaced tool names (`namespace__local`) and namespaced registration.
pub mod namespace;
/// Nested tool calls from inside a tool call.
pub mod nested;
pub mod path;
/// Allow/ask/deny permission plane: invocation policy, resource rules, and asks.
pub mod permission;
#[doc(hidden)]
#[path = "permission/policy/batch_types.rs"]
pub mod permission_batch;
/// Generic in-lock post-write file normalization plane.
pub mod post_write;
/// Project-root path boundary shared by the builtin file tools (ADR-0026).
pub mod project_scope;
mod registry;
pub mod rewrite;
mod skill;
/// Tool trait, registry, and permission class metadata.
pub mod tool;
#[doc(hidden)]
pub mod tool_host;

pub use agents::AgentDef;
pub use interaction::{
    InteractionError, InteractionPlane, QuestionAnswer, QuestionInfo, QuestionKind, QuestionOption,
    QuestionPrompt, QuestionReply, QuestionRequest,
};
pub use namespace::{
    InvalidNamespacedName, NAMESPACE_SEPARATOR, ToolNamespace, namespace_of, namespaced_name,
};
pub use nested::{NestedAgentRunOutcome, NestedAgentRunRequest, NestedToolPlane, NestedTools};
pub use permission::{
    Action, AskRequest, Decision, ExactSubject, GrantScope, Invocation, InvocationDecision,
    InvocationPolicy, InvocationRule, Mode, ParsedRule, PermissionError, PermissionInterceptor,
    PermissionModel, PermissionPlane, PermissionPolicy, PermissionRuleError, PermissionRuleSpec,
    PermissionRules, PermissionTarget, ProjectTrust, ProjectTrustStatus, RememberScope, Resource,
    Rule, external_directory_grant_matches, format_rule_for_grant, glob_match,
};
pub use post_write::{PostWriteNormalizer, PostWriteOutcome, PostWritePlane};
pub use project_scope::ProjectScope;
pub use skill::{
    MAX_SKILL_DESCRIPTION_CHARS, MAX_SKILL_NAME_CHARS, ParsedSkill, SkillCatalogEntry,
    SkillCatalogOrigin, SkillDiagnostic, SkillDiagnosticKind, SkillDiscovery, SkillError,
    SkillInfo, SkillParseError, SkillPlane, is_embedded_skill, skill_name_problem, skills_section,
};
pub use tool::{
    AliasVisibility, DuplicateName, ExtensionPlane, ExtensionPlaneId, ExtensionPlanes, NamedTool,
    Notices, ParentSession, RESERVED_KERNEL_TOOLS, ResolvedTool, Tool, ToolCtx, ToolError,
    ToolOperation, ToolPermission, ToolRegistry, ToolRegistrySnapshot, ToolResultPolicy,
    ToolViewFlags, ToolViewInject, is_reserved_kernel_tool,
};

/// Serialized byte budget for coding tool attachments.
pub const MAX_CODING_ATTACHMENT_BYTES: usize = 2 * 1024 * 1024;

pub mod host_runtime;
