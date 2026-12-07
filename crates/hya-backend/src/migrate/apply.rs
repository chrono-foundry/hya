//! Conflict detection and comment-preserving application of a [`MigrationPlan`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use toml::Value as TV;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value, value};

use super::plan::{
    ActionDisposition, ActionScope, CredentialNote, CredentialNoteKind, DetectedSource,
    InteroperableNote, MigratedMcpServer, MigratedModelEntry, MigratedProvider, MigrationAction,
    MigrationConflict, MigrationContext, MigrationOptions, MigrationPlan, MigrationReport,
    PlannedAction, SourceDiscovery, SourceKind, UnsupportedItem,
};
use crate::app::agent_model_config::{atomic_replace, lock_for};
use crate::app::auth::{AuthCredential, JsonFileCredentialStore};
use crate::app::config::{self, read_document, set_value, table_at, write_document};
use crate::plugin::mcp::McpServerConfig;
use crate::plugin::mcp::bridge::valid_server_name;
use crate::provider::ExposeSecret as _;

/// Resolve dispositions and conflicts against existing Hya files without mutating anything.
pub(crate) fn build_plan(
    ctx: &MigrationContext,
    opts: &MigrationOptions,
    discoveries: Vec<(SourceKind, SourceDiscovery)>,
) -> Result<MigrationPlan> {
    let user_cfg_table = read_toml_opt(&ctx.config_file);
    let project_cfg_table = ctx.project_config_file().and_then(|p| read_toml_opt(&p));
    let models_table = read_toml_opt(&ctx.models_file);
    let auth_store = JsonFileCredentialStore::new(ctx.auth_file.clone());

    let mut discovered_sources = Vec::new();
    let mut actions = Vec::new();
    let mut conflicts = Vec::new();
    let mut unsupported: Vec<UnsupportedItem> = Vec::new();
    let mut already_interoperable: Vec<InteroperableNote> = Vec::new();
    let mut credential_notes: Vec<CredentialNote> = Vec::new();

    // Tracks `(target_path, conflict_key) -> claiming source` for actions already accepted in this run.
    let mut claimed: BTreeMap<(PathBuf, String), SourceKind> = BTreeMap::new();
    // Tracks `target_path` of AGENTS.md already accepted for writing in this run (multi-source append).
    let mut agents_md_written_in_run: BTreeSet<PathBuf> = BTreeSet::new();

    for (source, disc) in discoveries {
        if !disc.files.is_empty()
            || !disc.actions.is_empty()
            || !disc.unsupported.is_empty()
            || !disc.already_interoperable.is_empty()
            || !disc.credential_notes.is_empty()
        {
            let mut files = disc.files;
            files.sort();
            files.dedup();
            discovered_sources.push(DetectedSource {
                source,
                display_name: source.display_name(),
                files,
            });
        }

        unsupported.extend(disc.unsupported);
        already_interoperable.extend(disc.already_interoperable);
        credential_notes.extend(disc.credential_notes);

        for action in disc.actions {
            let target_path = action.target_path().to_path_buf();
            let key = action.conflict_key();
            let claim_key = (target_path.clone(), key.clone());

            // Check conflict against an earlier source in the same migration run.
            if !matches!(action, MigrationAction::MergeContextMarkdown { .. })
                && let Some(&prev_src) = claimed.get(&claim_key)
            {
                let reason = format!(
                    "already set by {} earlier in this migration",
                    prev_src.display_name()
                );
                conflicts.push(MigrationConflict {
                    source: action.source(),
                    source_path: action.source_path().to_path_buf(),
                    target_path: target_path.clone(),
                    key,
                    reason: reason.clone(),
                    will_overwrite: false,
                });
                if let MigrationAction::SaveCredential {
                    provider_id,
                    source,
                    source_path,
                    ..
                } = &action
                {
                    credential_notes.push(CredentialNote {
                        source: *source,
                        source_path: source_path.clone(),
                        provider_id: provider_id.clone(),
                        kind: CredentialNoteKind::ApiKeySkippedConflict,
                        message: format!("API key skipped ({reason})"),
                        hint: None,
                    });
                }
                actions.push(PlannedAction {
                    action,
                    disposition: ActionDisposition::SkipConflict { existing: reason },
                });
                continue;
            }

            let disposition = evaluate_action(
                &action,
                opts.force,
                user_cfg_table.as_ref(),
                project_cfg_table.as_ref(),
                models_table.as_ref(),
                &auth_store,
                &agents_md_written_in_run,
            );

            match &disposition {
                ActionDisposition::Apply => {
                    claimed.insert(claim_key, action.source());
                    if matches!(action, MigrationAction::MergeContextMarkdown { .. }) {
                        agents_md_written_in_run.insert(target_path.clone());
                    }
                    if let MigrationAction::SaveCredential {
                        provider_id,
                        source,
                        source_path,
                        note,
                        ..
                    } = &action
                    {
                        credential_notes.push(CredentialNote {
                            source: *source,
                            source_path: source_path.clone(),
                            provider_id: provider_id.clone(),
                            kind: CredentialNoteKind::ApiKeyImported,
                            message: format!("API key imported into auth.json (0600; {note})"),
                            hint: None,
                        });
                    }
                }
                ActionDisposition::Overwrite { existing } => {
                    claimed.insert(claim_key, action.source());
                    if matches!(action, MigrationAction::MergeContextMarkdown { .. }) {
                        agents_md_written_in_run.insert(target_path.clone());
                    }
                    conflicts.push(MigrationConflict {
                        source: action.source(),
                        source_path: action.source_path().to_path_buf(),
                        target_path: target_path.clone(),
                        key,
                        reason: existing.clone(),
                        will_overwrite: true,
                    });
                    if let MigrationAction::SaveCredential {
                        provider_id,
                        source,
                        source_path,
                        note,
                        ..
                    } = &action
                    {
                        credential_notes.push(CredentialNote {
                            source: *source,
                            source_path: source_path.clone(),
                            provider_id: provider_id.clone(),
                            kind: CredentialNoteKind::ApiKeyImported,
                            message: format!(
                                "API key overwrites existing auth.json entry (--force; {note})"
                            ),
                            hint: None,
                        });
                    }
                }
                ActionDisposition::SkipConflict { existing } => {
                    conflicts.push(MigrationConflict {
                        source: action.source(),
                        source_path: action.source_path().to_path_buf(),
                        target_path: target_path.clone(),
                        key,
                        reason: existing.clone(),
                        will_overwrite: false,
                    });
                    if let MigrationAction::SaveCredential {
                        provider_id,
                        source,
                        source_path,
                        ..
                    } = &action
                    {
                        credential_notes.push(CredentialNote {
                            source: *source,
                            source_path: source_path.clone(),
                            provider_id: provider_id.clone(),
                            kind: CredentialNoteKind::ApiKeySkippedConflict,
                            message: "existing credential in auth.json preserved (pass --force to overwrite)".into(),
                            hint: None,
                        });
                    }
                }
                ActionDisposition::SkipIdentical => {}
            }

            actions.push(PlannedAction {
                action,
                disposition,
            });
        }
    }

    Ok(MigrationPlan {
        scope: opts.scope,
        force: opts.force,
        discovered_sources,
        actions,
        conflicts,
        unsupported,
        already_interoperable,
        credential_notes,
    })
}

fn read_toml_opt(path: &Path) -> Option<toml::Table> {
    let raw = fs::read_to_string(path).ok()?;
    toml::from_str(&raw).ok()
}

fn evaluate_action(
    action: &MigrationAction,
    force: bool,
    user_cfg: Option<&toml::Table>,
    project_cfg: Option<&toml::Table>,
    models: Option<&toml::Table>,
    auth_store: &JsonFileCredentialStore,
    agents_md_written_in_run: &BTreeSet<PathBuf>,
) -> ActionDisposition {
    let cfg_table = |scope: ActionScope| match scope {
        ActionScope::User => user_cfg,
        ActionScope::Project => project_cfg,
    };

    match action {
        MigrationAction::SetDefaultModel { scope, model, .. } => {
            let existing = cfg_table(*scope)
                .and_then(|t| t.get("default_model"))
                .and_then(TV::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match existing {
                None => ActionDisposition::Apply,
                Some(cur) if cur == model => ActionDisposition::SkipIdentical,
                // Starter default written by first_run_config_bootstrap is replaceable without --force.
                Some("hya/offline") if *scope == ActionScope::User => ActionDisposition::Apply,
                Some(cur) => {
                    conflict_disposition(force, format!("existing default_model = \"{cur}\""))
                }
            }
        }
        MigrationAction::SetReasoning { scope, effort, .. } => {
            let existing = cfg_table(*scope)
                .and_then(|t| t.get("reasoning"))
                .and_then(TV::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match existing {
                None => ActionDisposition::Apply,
                Some(cur) if cur == effort => ActionDisposition::SkipIdentical,
                Some(cur) => conflict_disposition(force, format!("existing reasoning = \"{cur}\"")),
            }
        }
        MigrationAction::UpsertMcpServer { scope, name, .. } => {
            let exists = cfg_table(*scope)
                .and_then(|t| t.get("mcp"))
                .and_then(TV::as_table)
                .is_some_and(|m| m.contains_key(name));
            if exists {
                conflict_disposition(force, format!("existing [mcp.{name}] entry"))
            } else {
                ActionDisposition::Apply
            }
        }
        MigrationAction::UpsertProvider { provider, .. } => {
            let exists = models
                .and_then(|t| t.get("providers"))
                .and_then(TV::as_table)
                .is_some_and(|p| p.contains_key(&provider.id));
            if exists {
                conflict_disposition(force, format!("existing [providers.{}] entry", provider.id))
            } else {
                ActionDisposition::Apply
            }
        }
        MigrationAction::SaveCredential {
            provider_id, token, ..
        } => match auth_store.load(provider_id) {
            Ok(Some(existing)) if existing.signed_in() => {
                if existing.access_token() == token.expose_secret().trim() {
                    ActionDisposition::SkipIdentical
                } else {
                    conflict_disposition(force, "existing saved credential in auth.json".into())
                }
            }
            _ => ActionDisposition::Apply,
        },
        MigrationAction::MergeContextMarkdown {
            target_path,
            content,
            ..
        } => {
            if agents_md_written_in_run.contains(target_path) {
                // Multiple sources contributing to AGENTS.md in the same run append cleanly.
                return ActionDisposition::Apply;
            }
            match fs::read_to_string(target_path) {
                Ok(existing) => {
                    if existing.trim() == content.trim() || existing.contains(content.trim()) {
                        ActionDisposition::SkipIdentical
                    } else {
                        conflict_disposition(force, "existing AGENTS.md file".into())
                    }
                }
                Err(_) => ActionDisposition::Apply,
            }
        }
        MigrationAction::CopyCommandFile {
            source_path,
            target_path,
            ..
        } => match (fs::read(source_path), fs::read(target_path)) {
            (Ok(src), Ok(dst)) if src == dst => ActionDisposition::SkipIdentical,
            (_, Ok(_)) => conflict_disposition(force, "existing command file".into()),
            _ => ActionDisposition::Apply,
        },
        MigrationAction::CopySkillDir { target_path, .. } => {
            if target_path.exists() {
                conflict_disposition(force, "existing skill entry".into())
            } else {
                ActionDisposition::Apply
            }
        }
    }
}

fn conflict_disposition(force: bool, existing: String) -> ActionDisposition {
    if force {
        ActionDisposition::Overwrite { existing }
    } else {
        ActionDisposition::SkipConflict { existing }
    }
}

/// Execute all applicable actions in `plan` (or return immediately when `opts.dry_run`).
pub(crate) fn execute_plan(
    ctx: &MigrationContext,
    plan: MigrationPlan,
    dry_run: bool,
) -> Result<MigrationReport> {
    if dry_run {
        let summary = plan.summary(0, 0);
        return Ok(MigrationReport {
            dry_run: true,
            plan,
            summary,
        });
    }

    let mut user_cfg_actions = Vec::new();
    let mut project_cfg_actions: BTreeMap<PathBuf, Vec<&MigrationAction>> = BTreeMap::new();
    let mut provider_actions = Vec::new();
    let mut cred_actions = Vec::new();
    let mut agents_md_actions: BTreeMap<PathBuf, Vec<&MigrationAction>> = BTreeMap::new();
    let mut file_actions = Vec::new();

    let mut applied = 0usize;
    let mut overwritten = 0usize;

    for pa in &plan.actions {
        match pa.disposition {
            ActionDisposition::Apply => applied += 1,
            ActionDisposition::Overwrite { .. } => overwritten += 1,
            ActionDisposition::SkipConflict { .. } | ActionDisposition::SkipIdentical => continue,
        }
        match &pa.action {
            MigrationAction::SetDefaultModel {
                scope: ActionScope::User,
                ..
            }
            | MigrationAction::SetReasoning {
                scope: ActionScope::User,
                ..
            }
            | MigrationAction::UpsertMcpServer {
                scope: ActionScope::User,
                ..
            } => user_cfg_actions.push(&pa.action),
            MigrationAction::SetDefaultModel {
                scope: ActionScope::Project,
                target_path,
                ..
            }
            | MigrationAction::SetReasoning {
                scope: ActionScope::Project,
                target_path,
                ..
            }
            | MigrationAction::UpsertMcpServer {
                scope: ActionScope::Project,
                target_path,
                ..
            } => {
                project_cfg_actions
                    .entry(target_path.clone())
                    .or_default()
                    .push(&pa.action);
            }
            MigrationAction::UpsertProvider { .. } => provider_actions.push(&pa.action),
            MigrationAction::SaveCredential { .. } => cred_actions.push(&pa.action),
            MigrationAction::MergeContextMarkdown { target_path, .. } => {
                agents_md_actions
                    .entry(target_path.clone())
                    .or_default()
                    .push(&pa.action);
            }
            MigrationAction::CopyCommandFile { .. } | MigrationAction::CopySkillDir { .. } => {
                file_actions.push(&pa.action);
            }
        }
    }

    if !user_cfg_actions.is_empty() {
        apply_user_config(&ctx.config_file, &user_cfg_actions)?;
    }

    for (proj_cfg, acts) in &project_cfg_actions {
        apply_project_config(&ctx.config_file, proj_cfg, acts)?;
    }

    if !provider_actions.is_empty() {
        apply_models_file(&ctx.models_file, &provider_actions)?;
    }

    if !cred_actions.is_empty() {
        apply_credentials(&ctx.auth_file, &cred_actions)?;
    }

    for (target, acts) in &agents_md_actions {
        apply_agents_md(target, acts)?;
    }

    for act in &file_actions {
        match act {
            MigrationAction::CopyCommandFile {
                source_path,
                target_path,
                ..
            } => {
                let body = fs::read_to_string(source_path)
                    .with_context(|| format!("read command {}", source_path.display()))?;
                atomic_replace(target_path, &body, None)
                    .with_context(|| format!("write command {}", target_path.display()))?;
            }
            MigrationAction::CopySkillDir {
                source_path,
                target_path,
                ..
            } => {
                copy_skill_entry(source_path, target_path)?;
            }
            _ => {}
        }
    }

    let summary = plan.summary(applied, overwritten);
    Ok(MigrationReport {
        dry_run: false,
        plan,
        summary,
    })
}

fn apply_user_config(path: &Path, actions: &[&MigrationAction]) -> Result<()> {
    let _lock = lock_for(path)?;
    let mut doc = read_document(path)?;
    apply_config_actions_to_doc(&mut doc, actions)?;
    write_document(path, &doc).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

fn apply_project_config(
    base_cfg: &Path,
    proj_cfg: &Path,
    actions: &[&MigrationAction],
) -> Result<()> {
    let _lock = lock_for(proj_cfg)?;
    let raw = match fs::read_to_string(proj_cfg) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            "# Project configuration for Hya\n".to_owned()
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", proj_cfg.display())),
    };
    let mut doc: DocumentMut = raw
        .parse()
        .with_context(|| format!("parse {}", proj_cfg.display()))?;
    apply_config_actions_to_doc(&mut doc, actions)?;
    let rendered = doc.to_string();
    let parsed: toml::Table =
        toml::from_str(&rendered).with_context(|| format!("validate {}", proj_cfg.display()))?;
    config::validate_project(base_cfg, &parsed)
        .with_context(|| format!("validate project config {}", proj_cfg.display()))?;
    if let Some(mcp_val) = parsed.get("mcp") {
        let map: BTreeMap<String, McpServerConfig> = mcp_val
            .clone()
            .try_into()
            .with_context(|| format!("validate [mcp] in {}", proj_cfg.display()))?;
        for id in map.keys() {
            ensure!(
                valid_server_name(id),
                "invalid MCP server name `{id}` in {}",
                proj_cfg.display()
            );
        }
    }
    atomic_replace(proj_cfg, &rendered, None)
        .with_context(|| format!("write {}", proj_cfg.display()))?;
    Ok(())
}

fn apply_config_actions_to_doc(doc: &mut DocumentMut, actions: &[&MigrationAction]) -> Result<()> {
    for act in actions {
        match act {
            MigrationAction::SetDefaultModel { model, .. } => {
                set_value(doc.as_table_mut(), "default_model", model.as_str());
            }
            MigrationAction::SetReasoning { effort, .. } => {
                set_value(doc.as_table_mut(), "reasoning", effort.as_str());
            }
            MigrationAction::UpsertMcpServer { name, config, .. } => {
                let mcp = table_at(doc.as_table_mut(), "mcp")?;
                mcp.remove(name);
                let mut tbl = Table::new();
                write_mcp_table(&mut tbl, config);
                mcp.insert(name, Item::Table(tbl));
            }
            _ => {}
        }
    }
    Ok(())
}

fn write_mcp_table(tbl: &mut Table, cfg: &MigratedMcpServer) {
    if !cfg.command.is_empty() {
        let mut arr = Array::new();
        for arg in &cfg.command {
            arr.push(arg.as_str());
        }
        tbl.insert("command", value(arr));
    }
    if let Some(url) = &cfg.url {
        tbl.insert("url", value(url.as_str()));
    }
    if let Some(transport) = &cfg.transport {
        tbl.insert("transport", value(transport.as_str()));
    }
    if !cfg.env.is_empty() {
        let mut inline = InlineTable::new();
        for (k, v) in &cfg.env {
            inline.insert(k.as_str(), Value::from(v.as_str()));
        }
        tbl.insert("env", Item::Value(Value::InlineTable(inline)));
    }
    if let Some(enabled) = cfg.enabled {
        tbl.insert("enabled", value(enabled));
    }
    if let Some(timeout_ms) = cfg.timeout_ms
        && let Ok(ms) = i64::try_from(timeout_ms)
    {
        tbl.insert("timeout_ms", value(ms));
    }
    if let Some(desc) = &cfg.description {
        tbl.insert("description", value(desc.as_str()));
    }
}

fn apply_models_file(models_path: &Path, actions: &[&MigrationAction]) -> Result<()> {
    config::edit_models_at(models_path, |doc| {
        let providers = table_at(doc.as_table_mut(), "providers")?;
        for act in actions {
            if let MigrationAction::UpsertProvider { provider, .. } = act {
                write_provider_entry(providers, provider)?;
            }
        }
        Ok((true, ()))
    })
    .map_err(|e| anyhow::anyhow!("{e}"))
}

fn write_provider_entry(
    providers: &mut dyn toml_edit::TableLike,
    provider: &MigratedProvider,
) -> Result<()> {
    let p = table_at(providers, &provider.id)?;
    set_value(p, "kind", provider.kind.as_str());
    if let Some(url) = &provider.base_url {
        set_value(p, "base_url", url.as_str());
    }
    if let Some(key_ref) = &provider.api_key_ref {
        set_value(p, "api_key", key_ref.as_str());
    }
    if !provider.headers.is_empty() {
        let mut inline = InlineTable::new();
        for (k, v) in &provider.headers {
            inline.insert(k.as_str(), Value::from(v.as_str()));
        }
        p.insert("headers", Item::Value(Value::InlineTable(inline)));
    }
    if !provider.models.is_empty() {
        let mut arr = Array::new();
        for m in &provider.models {
            arr.push(model_entry_value(m));
        }
        p.insert("models", value(arr));
    } else if !p.contains_key("models") {
        p.insert("models", value(Array::new()));
    }
    Ok(())
}

fn model_entry_value(m: &MigratedModelEntry) -> Value {
    if m.display_name.is_none()
        && m.context_limit.is_none()
        && m.output_limit.is_none()
        && m.reasoning.is_none()
    {
        return Value::from(m.id.as_str());
    }
    let mut t = InlineTable::new();
    t.insert("id", Value::from(m.id.as_str()));
    if let Some(name) = &m.display_name {
        t.insert("name", Value::from(name.as_str()));
    }
    if let Some(r) = m.reasoning {
        t.insert("reasoning", Value::from(r));
    }
    if m.context_limit.is_some() || m.output_limit.is_some() {
        let mut lim = InlineTable::new();
        if let Some(c) = m.context_limit {
            lim.insert("context", Value::from(i64::from(c)));
        }
        if let Some(o) = m.output_limit {
            lim.insert("output", Value::from(i64::from(o)));
        }
        t.insert("limit", Value::InlineTable(lim));
    }
    Value::InlineTable(t)
}

fn apply_credentials(auth_file: &Path, actions: &[&MigrationAction]) -> Result<()> {
    let store = JsonFileCredentialStore::new(auth_file.to_path_buf());
    for act in actions {
        if let MigrationAction::SaveCredential {
            provider_id, token, ..
        } = act
        {
            store
                .save(
                    provider_id,
                    &AuthCredential::Api {
                        token: token.expose_secret().trim().to_owned(),
                    },
                )
                .with_context(|| format!("save credential for `{provider_id}`"))?;
        }
    }
    Ok(())
}

fn apply_agents_md(target: &Path, actions: &[&MigrationAction]) -> Result<()> {
    let mut combined = String::new();
    for (idx, act) in actions.iter().enumerate() {
        let MigrationAction::MergeContextMarkdown {
            source_label,
            content,
            ..
        } = act
        else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        if idx == 0 {
            combined.push_str(trimmed);
            combined.push('\n');
        } else {
            combined.push_str(&format!("\n<!-- Imported from {source_label} -->\n\n"));
            combined.push_str(trimmed);
            combined.push('\n');
        }
    }
    if !combined.is_empty() {
        atomic_replace(target, &combined, None)
            .with_context(|| format!("write {}", target.display()))?;
    }
    Ok(())
}

fn copy_skill_entry(src: &Path, dst: &Path) -> Result<()> {
    let canon_src = src
        .canonicalize()
        .with_context(|| format!("resolve skill source {}", src.display()))?;
    if canon_src.is_file() {
        let bytes =
            fs::read(&canon_src).with_context(|| format!("read skill {}", src.display()))?;
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(dst, bytes).with_context(|| format!("write skill {}", dst.display()))?;
        return Ok(());
    }
    if dst.exists() {
        if dst.is_dir() {
            fs::remove_dir_all(dst)
                .with_context(|| format!("remove existing skill {}", dst.display()))?;
        } else {
            fs::remove_file(dst)
                .with_context(|| format!("remove existing skill file {}", dst.display()))?;
        }
    }
    copy_dir_bounded(&canon_src, &canon_src, dst)
}

fn copy_dir_bounded(boundary: &Path, src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let path = entry.path();
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(boundary) {
            continue;
        }
        let target = dst.join(entry.file_name());
        if canon.is_dir() {
            copy_dir_bounded(boundary, &canon, &target)?;
        } else if canon.is_file() {
            fs::copy(&canon, &target)
                .with_context(|| format!("copy {} to {}", canon.display(), target.display()))?;
        }
    }
    Ok(())
}
