//! Configured project references (`references:` / `reference:`): git repository
//! materialization, `<available_references>` XML system-prompt injection, and
//! `Action::ExternalDirectory` auto-approval via [`NativeHook`].

mod cache;
mod entries;
mod repository;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use hya_runtime_abi::hya_proto::SessionId;
use hya_runtime_abi::hya_tool::{Action, Decision, Resource, external_directory_grant_matches};
use hya_runtime_abi::{HookPoint, HostError, HostRuntime, NativeChatParamsInput, NativeHook};
use serde_json::{Map, Value};

use crate::BUNDLE_ID;

const HOOK_POINTS: &[HookPoint] = &[HookPoint::ChatParams, HookPoint::PermissionAsk];

/// Native hook injecting `<available_references>` into completion system prompts
/// and approving `ExternalDirectory` access to configured reference directories.
pub struct WorkspaceReferencesHook {
    runtime: Arc<dyn HostRuntime>,
}

impl WorkspaceReferencesHook {
    /// Construct the references hook backed by `runtime`.
    #[must_use]
    pub fn new(runtime: Arc<dyn HostRuntime>) -> Self {
        Self { runtime }
    }

    async fn load_references(&self, workdir: &Path, materialize: bool) -> Vec<Value> {
        let mut merged = Map::new();
        if let Ok(global) = self.runtime.catalog_reader().global_config().await
            && let Some(map) = entries::reference_entries(&global)
        {
            for (k, v) in map {
                merged.insert(k.clone(), v.clone());
            }
        }
        if let Ok(bundle) = self.runtime.catalog_reader().bundle_config(BUNDLE_ID).await
            && let Some(map) = entries::reference_entries(&bundle)
        {
            for (k, v) in map {
                merged.insert(k.clone(), v.clone());
            }
        }
        if merged.is_empty() {
            return Vec::new();
        }
        let references: Vec<Value> = merged
            .iter()
            .filter_map(|(name, entry)| {
                entries::valid_alias(name)
                    .then(|| entries::reference(name, entry, workdir))
                    .flatten()
            })
            .collect();
        if materialize {
            entries::materialize_git(&references);
        }
        references
    }

    async fn session_workdir(&self, session: SessionId) -> Option<PathBuf> {
        self.runtime
            .session_store()
            .session_metadata(session)
            .await
            .ok()
            .flatten()
            .and_then(|meta| meta.workdir)
            .map(PathBuf::from)
    }
}

#[async_trait]
impl NativeHook for WorkspaceReferencesHook {
    fn id(&self) -> &str {
        "workspace-references"
    }

    fn hook_points(&self) -> &[HookPoint] {
        HOOK_POINTS
    }

    async fn chat_params(&self, mut input: NativeChatParamsInput) -> Result<Value, HostError> {
        let Some(workdir) = self.session_workdir(input.session).await else {
            return Ok(input.params);
        };
        let references = self.load_references(&workdir, true).await;
        let Some(block) = render_reference_guidance(references) else {
            return Ok(input.params);
        };
        if let Some(map) = input.params.as_object_mut() {
            let existing = map
                .get("system")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !existing.contains("<available_references>") {
                let updated = if existing.trim().is_empty() {
                    block
                } else {
                    format!("{}\n\n{block}", existing.trim_end())
                };
                map.insert("system".to_string(), Value::String(updated));
            }
        }
        Ok(input.params)
    }

    async fn permission_ask(
        &self,
        session: Option<SessionId>,
        action: Action,
        resource: &Resource,
    ) -> Result<Option<Decision>, HostError> {
        if action != Action::ExternalDirectory {
            return Ok(None);
        }
        let (Some(session), Resource::Path(target)) = (session, resource) else {
            return Ok(None);
        };
        let Some(workdir) = self.session_workdir(session).await else {
            return Ok(None);
        };
        let references = self.load_references(&workdir, false).await;
        for reference in references {
            let Some(path) = reference.get("path").and_then(Value::as_str) else {
                continue;
            };
            let dir = PathBuf::from(path);
            let canonical = std::fs::canonicalize(&dir).unwrap_or(dir);
            let pattern = canonical.join("*").to_string_lossy().replace('\\', "/");
            if external_directory_grant_matches(&pattern, target) {
                return Ok(Some(Decision::AllowOnce));
            }
        }
        Ok(None)
    }
}

/// Render sorted described project references into the `<available_references>` XML block.
fn render_reference_guidance(references: Vec<Value>) -> Option<String> {
    let mut references: Vec<_> = references
        .into_iter()
        .filter(|reference| {
            reference
                .get("description")
                .and_then(Value::as_str)
                .is_some()
        })
        .collect();
    references.sort_by_key(|reference| {
        reference
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    });

    let mut lines = vec![
        "Project references provide additional directories that can be accessed when relevant."
            .to_string(),
        "<available_references>".to_string(),
    ];
    for reference in references {
        let (Some(name), Some(path), Some(description)) = (
            reference.get("name").and_then(Value::as_str),
            reference.get("path").and_then(Value::as_str),
            reference.get("description").and_then(Value::as_str),
        ) else {
            continue;
        };
        lines.extend([
            "  <reference>".to_string(),
            format!("    <name>{name}</name>"),
            format!("    <path>{path}</path>"),
            format!("    <description>{description}</description>"),
            "  </reference>".to_string(),
        ]);
    }
    if lines.len() == 2 {
        return None;
    }
    lines.push("</available_references>".to_string());
    Some(lines.join("\n"))
}
