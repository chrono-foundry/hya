use std::path::Path;

use super::ApprovalGroupKey;

/// Process-local identity of an issued capability.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct GrantId(pub u64);

/// Lifetime of a host-issued capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalScope {
    /// One identified invocation.
    Call,
    /// The issuing tool step.
    Step,
    /// The issuing turn.
    Turn,
    /// The issuing session.
    Session,
}

/// How a grant is compared with a capability.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatchMode {
    /// Full normalized key equality.
    Key,
    /// Canonical directory and effect class equality.
    ExactDirectory,
}

/// An in-memory approval. The engine owns its scope and charges its budget.
#[derive(Clone, Debug)]
pub struct ScopedGrant {
    /// Rule label or effect identity.
    pub tool_or_effect: String,
    /// Displayed normalized pattern.
    pub pattern: String,
    /// Comparison to perform.
    pub match_mode: MatchMode,
    /// Issuing scope.
    pub scope: ApprovalScope,
    /// Uses left, or unlimited when absent.
    pub remaining_budget: Option<u32>,
    /// Policy generation that issued the grant.
    pub issued_at_generation: u64,
    key: ApprovalGroupKey,
}

impl ScopedGrant {
    /// Bind a grant to one group and force exact matching for external directories.
    #[must_use]
    pub fn new(
        key: ApprovalGroupKey,
        scope: ApprovalScope,
        remaining_budget: Option<u32>,
        issued_at_generation: u64,
    ) -> Self {
        Self {
            tool_or_effect: key.tool.clone(),
            pattern: key.pattern.clone(),
            match_mode: if key.tool == "ExternalDir" {
                MatchMode::ExactDirectory
            } else {
                MatchMode::Key
            },
            scope,
            remaining_budget,
            issued_at_generation,
            key,
        }
    }

    /// Exact approval identity, suitable for persisting a session grant.
    pub fn selector(&self) -> &ApprovalGroupKey {
        &self.key
    }

    /// Compare capability identities without glob matching.
    #[must_use]
    pub fn matches(&self, key: &ApprovalGroupKey) -> bool {
        if self.remaining_budget == Some(0) || self.key.effect() != key.effect() {
            return false;
        }
        if self.match_mode == MatchMode::ExactDirectory || key.tool == "ExternalDir" {
            return self
                .key
                .canonical_directory()
                .is_some_and(|dir| key.canonical_directory() == Some(dir));
        }
        self.key == *key
    }

    /// Canonical external directory, when one was resolved.
    #[must_use]
    pub fn directory(&self) -> Option<&Path> {
        self.key.canonical_directory()
    }
}
