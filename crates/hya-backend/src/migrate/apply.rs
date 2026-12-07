//! Conflict detection and comment-preserving application of a [`MigrationPlan`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use toml::Value as TV;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, Value, value};

use super::plan::{
    ActionDisposition, ActionScope, CredentialNote, CredentialNoteKind, DetectedSource,
    InteroperableNote, MigratedMcpServer, MigratedModelEntry, MigratedProvider, MigrationAction,
    MigrationConflict, MigrationContext, MigrationOptions, MigrationPlan, MigrationReport,
    PlannedAction, SourceDiscovery, SourceKind, UnsupportedItem, format_toml_error,
    is_safe_relative_path,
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
    let src_roots = migration_source_roots(ctx);

    let mut needs_user_cfg = false;
    let mut needs_project_cfg = false;
    let mut needs_models = false;
    for (_, disc) in &discoveries {
        for action in &disc.actions {
            validate_destination_read_only(ctx, action, &src_roots)?;
            match action {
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
                } => needs_user_cfg = true,
                MigrationAction::SetDefaultModel {
                    scope: ActionScope::Project,
                    ..
                }
                | MigrationAction::SetReasoning {
                    scope: ActionScope::Project,
                    ..
                }
                | MigrationAction::UpsertMcpServer {
                    scope: ActionScope::Project,
                    ..
                } => needs_project_cfg = true,
                MigrationAction::UpsertProvider { .. } => needs_models = true,
                _ => {}
            }
        }
    }

    let user_cfg_table = if needs_user_cfg {
        read_toml_checked(&ctx.config_file)?
    } else {
        None
    };
    let project_cfg_table = if needs_project_cfg {
        match ctx.project_config_file() {
            Some(p) => read_toml_checked(&p)?,
            None => None,
        }
    } else {
        None
    };
    let models_table = if needs_models {
        read_toml_checked(&ctx.models_file)?
    } else {
        None
    };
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
    // Tracks `(source, provider_id) -> skip reason` for provider routes skipped due to conflict.
    let mut skipped_provider_routes: BTreeMap<(SourceKind, String), String> = BTreeMap::new();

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

            // Skip credentials whose associated provider route from the same source was skipped.
            if let MigrationAction::SaveCredential {
                provider_id,
                source: cred_source,
                source_path,
                ..
            } = &action
                && let Some(route_reason) =
                    skipped_provider_routes.get(&(*cred_source, provider_id.clone()))
            {
                let reason = format!(
                    "associated provider `[providers.{provider_id}]` skipped ({route_reason})"
                );
                conflicts.push(MigrationConflict {
                    source: *cred_source,
                    source_path: source_path.clone(),
                    target_path: target_path.clone(),
                    key,
                    reason: reason.clone(),
                    will_overwrite: false,
                });
                credential_notes.push(CredentialNote {
                    source: *cred_source,
                    source_path: source_path.clone(),
                    provider_id: provider_id.clone(),
                    kind: CredentialNoteKind::ApiKeySkippedConflict,
                    message: format!("API key skipped ({reason})"),
                    hint: Some(
                        "Pass --force to overwrite both the provider endpoint and credential."
                            .into(),
                    ),
                });
                actions.push(PlannedAction {
                    action,
                    disposition: ActionDisposition::SkipConflict { existing: reason },
                });
                continue;
            }

            // Check conflict against an earlier source in the same migration run.
            if !matches!(action, MigrationAction::MergeContextMarkdown { .. })
                && let Some(&prev_src) = claimed.get(&claim_key)
            {
                let reason = format!(
                    "already set by {} earlier in this migration",
                    prev_src.display_name()
                );
                if let MigrationAction::UpsertProvider {
                    source: prov_source,
                    provider,
                    ..
                } = &action
                {
                    skipped_provider_routes
                        .insert((*prov_source, provider.id.clone()), reason.clone());
                }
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
            )?;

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
                    if let MigrationAction::UpsertProvider {
                        source: prov_source,
                        provider,
                        ..
                    } = &action
                    {
                        skipped_provider_routes
                            .insert((*prov_source, provider.id.clone()), existing.clone());
                    }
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

fn read_toml_checked(path: &Path) -> Result<Option<toml::Table>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            anyhow::bail!("refusing to follow symlink at {}", path.display());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
    }
    let raw = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let table = toml::from_str(&raw)
        .map_err(|e| anyhow::anyhow!("{}", format_toml_error(path, &raw, e.span(), e.message())))?;
    Ok(Some(table))
}

fn evaluate_action(
    action: &MigrationAction,
    force: bool,
    user_cfg: Option<&toml::Table>,
    project_cfg: Option<&toml::Table>,
    models: Option<&toml::Table>,
    auth_store: &JsonFileCredentialStore,
    agents_md_written_in_run: &BTreeSet<PathBuf>,
) -> Result<ActionDisposition> {
    Ok(match action {
        MigrationAction::SetDefaultModel { scope, .. }
        | MigrationAction::SetReasoning { scope, .. }
        | MigrationAction::UpsertMcpServer { scope, .. } => toml_disposition(
            action,
            force,
            match scope {
                ActionScope::User => user_cfg,
                ActionScope::Project => project_cfg,
            },
        ),
        MigrationAction::UpsertProvider { .. } => toml_disposition(action, force, models),
        MigrationAction::SaveCredential {
            provider_id, token, ..
        } => credential_disposition(
            auth_store.preview(provider_id)?.as_ref(),
            token.expose_secret(),
            force,
        ),
        MigrationAction::MergeContextMarkdown {
            target_path,
            content,
            ..
        } => {
            if agents_md_written_in_run.contains(target_path) {
                // Multiple sources contributing to AGENTS.md in the same run append cleanly.
                return Ok(ActionDisposition::Apply);
            }
            match fs::symlink_metadata(target_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => ActionDisposition::Apply,
                Err(e) => {
                    return Err(e).with_context(|| format!("stat {}", target_path.display()));
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    anyhow::bail!("refusing to follow symlink at {}", target_path.display());
                }
                Ok(_) => {
                    let existing = fs::read_to_string(target_path)
                        .with_context(|| format!("read existing {}", target_path.display()))?;
                    if existing.trim() == content.trim() || existing.contains(content.trim()) {
                        ActionDisposition::SkipIdentical
                    } else {
                        conflict_disposition(force, "existing AGENTS.md file".into())
                    }
                }
            }
        }
        MigrationAction::CopyCommandFile {
            source_path,
            target_path,
            ..
        } => match fs::symlink_metadata(target_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ActionDisposition::Apply,
            Err(e) => return Err(e).with_context(|| format!("stat {}", target_path.display())),
            Ok(meta) if meta.file_type().is_symlink() => {
                anyhow::bail!("refusing to follow symlink at {}", target_path.display());
            }
            Ok(_) => {
                let src = fs::read(source_path)
                    .with_context(|| format!("read command {}", source_path.display()))?;
                let dst = fs::read(target_path)
                    .with_context(|| format!("read existing command {}", target_path.display()))?;
                if src == dst {
                    ActionDisposition::SkipIdentical
                } else {
                    conflict_disposition(force, "existing command file".into())
                }
            }
        },
        MigrationAction::CopySkillDir { target_path, .. } => {
            match fs::symlink_metadata(target_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => ActionDisposition::Apply,
                Err(e) => {
                    return Err(e).with_context(|| format!("stat {}", target_path.display()));
                }
                Ok(meta) if meta.file_type().is_symlink() => {
                    anyhow::bail!("refusing to follow symlink at {}", target_path.display());
                }
                Ok(_) => conflict_disposition(force, "existing skill entry".into()),
            }
        }
    })
}

fn credential_disposition(
    existing: Option<&AuthCredential>,
    token: &str,
    force: bool,
) -> ActionDisposition {
    match existing.filter(|c| c.signed_in()) {
        Some(c) if c.access_token() == token.trim() => ActionDisposition::SkipIdentical,
        Some(_) => conflict_disposition(force, "existing saved credential in auth.json".into()),
        None => ActionDisposition::Apply,
    }
}

fn toml_disposition(
    action: &MigrationAction,
    force: bool,
    table: Option<&toml::Table>,
) -> ActionDisposition {
    match action {
        MigrationAction::SetDefaultModel { scope, model, .. } => {
            let existing = table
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
        MigrationAction::SetReasoning { effort, .. } => {
            let existing = table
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
        MigrationAction::UpsertMcpServer { name, .. } => {
            let exists = table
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
            let exists = table
                .and_then(|t| t.get("providers"))
                .and_then(TV::as_table)
                .is_some_and(|p| p.contains_key(&provider.id));
            if exists {
                conflict_disposition(force, format!("existing [providers.{}] entry", provider.id))
            } else {
                ActionDisposition::Apply
            }
        }
        _ => unreachable!("TOML actions only"),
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
    mut plan: MigrationPlan,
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

    let src_roots = migration_source_roots(ctx);

    let mut user_cfg_actions = Vec::new();
    let mut project_cfg_actions: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    let mut provider_actions = Vec::new();
    let mut cred_actions = Vec::new();
    let mut agents_md_actions: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
    let mut file_actions = Vec::new();

    for (i, pa) in plan.actions.iter().enumerate() {
        if !pa.disposition.will_write() {
            continue;
        }
        validate_destination_read_only(ctx, &pa.action, &src_roots)?;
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
            } => user_cfg_actions.push(i),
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
                    .push(i);
            }
            MigrationAction::UpsertProvider { .. } => provider_actions.push(i),
            MigrationAction::SaveCredential { .. } => cred_actions.push(i),
            MigrationAction::MergeContextMarkdown { target_path, .. } => {
                agents_md_actions
                    .entry(target_path.clone())
                    .or_default()
                    .push(i);
            }
            MigrationAction::CopyCommandFile { .. } | MigrationAction::CopySkillDir { .. } => {
                file_actions.push(i);
            }
        }
    }

    // Preflight all affected destination TOML targets before performing any writes.
    if !user_cfg_actions.is_empty() {
        let _ = read_toml_checked(&ctx.config_file)?;
    }
    for proj_cfg in project_cfg_actions.keys() {
        let _ = read_toml_checked(proj_cfg)?;
    }
    if !provider_actions.is_empty() {
        let _ = read_toml_checked(&ctx.models_file)?;
    }

    if !user_cfg_actions.is_empty() {
        ensure_target_parent_safe(ctx, ActionScope::User, &ctx.config_file, &src_roots)?;
        apply_user_config(&ctx.config_file, &user_cfg_actions, &mut plan)?;
    }

    for (proj_cfg, acts) in &project_cfg_actions {
        ensure_target_parent_safe(ctx, ActionScope::Project, proj_cfg, &src_roots)?;
        apply_project_config(&ctx.config_file, proj_cfg, acts, &mut plan)?;
    }

    if !provider_actions.is_empty() {
        ensure_target_parent_safe(ctx, ActionScope::User, &ctx.models_file, &src_roots)?;
        apply_models_file(&ctx.models_file, &provider_actions, &mut plan)?;
    }

    if !cred_actions.is_empty() {
        ensure_target_parent_safe(ctx, ActionScope::User, &ctx.auth_file, &src_roots)?;
        apply_credentials(&ctx.auth_file, &cred_actions, &mut plan)?;
    }

    for (target, acts) in &agents_md_actions {
        let scope = plan.actions[acts[0]].action.scope();
        ensure_target_parent_safe(ctx, scope, target, &src_roots)?;
        apply_agents_md(target, acts, &mut plan)?;
    }

    for i in file_actions {
        let scope = plan.actions[i].action.scope();
        match &plan.actions[i].action {
            MigrationAction::CopyCommandFile {
                source_path,
                target_path,
                ..
            } => {
                let source_path = source_path.clone();
                let target_path = target_path.clone();
                let cmd_root = match scope {
                    ActionScope::User => ctx.user_commands_dir(),
                    ActionScope::Project => ctx
                        .project_commands_dir()
                        .context("missing project commands directory")?,
                };
                let rel = target_path
                    .strip_prefix(&cmd_root)
                    .with_context(|| format!("command target escapes {}", cmd_root.display()))?;
                ensure!(
                    is_safe_relative_path(rel),
                    "unsafe command target path {}",
                    target_path.display()
                );
                ensure_target_parent_safe(ctx, scope, &target_path, &src_roots)?;
                apply_command_file(&source_path, &target_path, i, &mut plan)?;
            }
            MigrationAction::CopySkillDir {
                source_path,
                target_path,
                ..
            } => {
                let source_path = source_path.clone();
                let target_path = target_path.clone();
                let skill_root = match scope {
                    ActionScope::User => ctx.user_skills_dir(),
                    ActionScope::Project => ctx
                        .project_skills_dir()
                        .context("missing project skills directory")?,
                };
                let rel = target_path
                    .strip_prefix(&skill_root)
                    .with_context(|| format!("skill target escapes {}", skill_root.display()))?;
                ensure!(
                    is_safe_relative_path(rel),
                    "unsafe skill target path {}",
                    target_path.display()
                );
                ensure_target_parent_safe(ctx, scope, &target_path, &src_roots)?;
                apply_skill_entry(&source_path, &target_path, i, &mut plan)?;
            }
            _ => {}
        }
    }

    let mut summary = plan.summary(0, 0);
    summary.applied = summary.to_apply;
    summary.overwritten = summary.to_overwrite;
    Ok(MigrationReport {
        dry_run: false,
        plan,
        summary,
    })
}

fn apply_user_config(path: &Path, actions: &[usize], plan: &mut MigrationPlan) -> Result<()> {
    let _lock = lock_for(path)?;
    ensure_not_symlink(path)?;
    let _ = read_toml_checked(path)?;
    let mut doc = read_document(path)?;
    if !apply_config_actions_to_doc(path, &mut doc, actions, plan)? {
        return Ok(());
    }
    write_document(path, &doc).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

fn apply_project_config(
    base_cfg: &Path,
    proj_cfg: &Path,
    actions: &[usize],
    plan: &mut MigrationPlan,
) -> Result<()> {
    let _lock = lock_for(proj_cfg)?;
    ensure_not_symlink(proj_cfg)?;
    let raw = match fs::read_to_string(proj_cfg) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            "# Project configuration for Hya\n".to_owned()
        }
        Err(e) => return Err(e).with_context(|| format!("read {}", proj_cfg.display())),
    };
    let mut doc: DocumentMut = raw.parse().map_err(|e: toml_edit::TomlError| {
        anyhow::anyhow!(
            "{}",
            format_toml_error(proj_cfg, &raw, e.span(), e.message())
        )
    })?;
    if !apply_config_actions_to_doc(proj_cfg, &mut doc, actions, plan)? {
        return Ok(());
    }
    let rendered = doc.to_string();
    let parsed: toml::Table = toml::from_str(&rendered).map_err(|e| {
        anyhow::anyhow!(
            "{}",
            format_toml_error(proj_cfg, &rendered, e.span(), e.message())
        )
    })?;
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

fn apply_config_actions_to_doc(
    path: &Path,
    doc: &mut DocumentMut,
    actions: &[usize],
    plan: &mut MigrationPlan,
) -> Result<bool> {
    let rendered = doc.to_string();
    let latest = toml::from_str(&rendered).map_err(|e| {
        anyhow::anyhow!(
            "{}",
            format_toml_error(path, &rendered, e.span(), e.message())
        )
    })?;
    let mut dirty = false;
    for &i in actions {
        if !recheck_toml(plan, i, &latest) {
            continue;
        }
        dirty = true;
        match &plan.actions[i].action {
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
    Ok(dirty)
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

fn apply_models_file(
    models_path: &Path,
    actions: &[usize],
    plan: &mut MigrationPlan,
) -> Result<()> {
    ensure_not_symlink(models_path)?;
    config::edit_models_at(models_path, |doc| {
        let rendered = doc.to_string();
        let latest: toml::Table = toml::from_str(&rendered).map_err(|e| {
            anyhow::anyhow!(
                "{}",
                format_toml_error(models_path, &rendered, e.span(), e.message())
            )
        })?;
        let mut dirty = false;
        let providers = table_at(doc.as_table_mut(), "providers")?;
        for &i in actions {
            if !recheck_toml(plan, i, &latest) {
                continue;
            }
            dirty = true;
            if let MigrationAction::UpsertProvider { provider, .. } = &plan.actions[i].action {
                write_provider_entry(providers, provider)?;
            }
        }
        Ok((dirty, ()))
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

fn recheck_toml(plan: &mut MigrationPlan, i: usize, latest: &toml::Table) -> bool {
    if plan.force {
        return true;
    }
    let disposition = toml_disposition(&plan.actions[i].action, false, Some(latest));
    record_recheck(plan, i, disposition)
}

fn record_recheck(plan: &mut MigrationPlan, i: usize, disposition: ActionDisposition) -> bool {
    if disposition.will_write() {
        return true;
    }
    let pa = &mut plan.actions[i];
    let action = &pa.action;
    if let MigrationAction::SaveCredential { provider_id, .. } = action {
        plan.credential_notes.retain(|n| {
            !(n.kind == CredentialNoteKind::ApiKeyImported
                && n.provider_id == *provider_id
                && n.source == action.source()
                && n.source_path == action.source_path())
        });
        if let ActionDisposition::SkipConflict { existing } = &disposition {
            plan.credential_notes.push(CredentialNote {
                source: action.source(),
                source_path: action.source_path().into(),
                provider_id: provider_id.clone(),
                kind: CredentialNoteKind::ApiKeySkippedConflict,
                message: existing.clone(),
                hint: None,
            });
        }
    }
    if let ActionDisposition::SkipConflict { existing } = &disposition {
        plan.conflicts.push(MigrationConflict {
            source: action.source(),
            source_path: action.source_path().into(),
            target_path: action.target_path().into(),
            key: action.conflict_key(),
            reason: existing.clone(),
            will_overwrite: false,
        });
    }
    pa.disposition = disposition;
    false
}

fn skipped_provider_conflict_reason(
    plan: &MigrationPlan,
    source: SourceKind,
    provider_id: &str,
) -> Option<String> {
    plan.actions.iter().find_map(|pa| {
        if let MigrationAction::UpsertProvider {
            source: prov_src,
            provider,
            ..
        } = &pa.action
            && *prov_src == source
            && provider.id == provider_id
            && let ActionDisposition::SkipConflict { existing } = &pa.disposition
        {
            return Some(format!(
                "associated provider `[providers.{provider_id}]` skipped ({existing})"
            ));
        }
        None
    })
}

fn apply_credentials(auth_file: &Path, actions: &[usize], plan: &mut MigrationPlan) -> Result<()> {
    ensure_not_symlink(auth_file)?;
    let store = JsonFileCredentialStore::new(auth_file.to_path_buf());
    for &i in actions {
        let (cred_source, provider_id, token_str, requires_provider_route) =
            match &plan.actions[i].action {
                MigrationAction::SaveCredential {
                    source,
                    provider_id,
                    token,
                    requires_provider_route,
                    ..
                } => (
                    *source,
                    provider_id.clone(),
                    token.expose_secret().trim().to_owned(),
                    *requires_provider_route,
                ),
                _ => continue,
            };

        if let Some(reason) = skipped_provider_conflict_reason(plan, cred_source, &provider_id) {
            record_recheck(
                plan,
                i,
                ActionDisposition::SkipConflict { existing: reason },
            );
            continue;
        }
        if requires_provider_route {
            let route_applied = plan.actions.iter().any(|pa| {
                matches!(
                    &pa.action,
                    MigrationAction::UpsertProvider { source, provider, .. }
                        if *source == cred_source && provider.id == provider_id
                ) && pa.disposition.will_write()
            });
            if !route_applied {
                record_recheck(
                    plan,
                    i,
                    ActionDisposition::SkipConflict {
                        existing: format!(
                            "associated provider `[providers.{provider_id}]` was not applied"
                        ),
                    },
                );
                continue;
            }
        }

        let mut disposition = ActionDisposition::Apply;
        store
            .save_if(
                &provider_id,
                &AuthCredential::Api {
                    token: token_str.clone(),
                },
                |existing| {
                    if !plan.force {
                        disposition = credential_disposition(existing, &token_str, false);
                    }
                    disposition.will_write()
                },
            )
            .with_context(|| format!("save credential for `{provider_id}`"))?;
        record_recheck(plan, i, disposition);
    }
    Ok(())
}

fn apply_agents_md(target: &Path, acts: &[usize], plan: &mut MigrationPlan) -> Result<()> {
    let mut combined = String::new();
    for (idx, &i) in acts.iter().enumerate() {
        let MigrationAction::MergeContextMarkdown {
            source_label,
            content,
            ..
        } = &plan.actions[i].action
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
    if combined.is_empty() {
        return Ok(());
    }

    let _lock = lock_for(target)?;
    ensure_not_symlink(target)?;

    if !plan.force {
        match fs::symlink_metadata(target) {
            Ok(_) => {
                let existing = fs::read_to_string(target)
                    .with_context(|| format!("read existing {}", target.display()))?;
                let disp =
                    if existing.trim() == combined.trim() || existing.contains(combined.trim()) {
                        ActionDisposition::SkipIdentical
                    } else {
                        ActionDisposition::SkipConflict {
                            existing: "existing AGENTS.md file".into(),
                        }
                    };
                for &i in acts {
                    record_recheck(plan, i, disp.clone());
                }
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat {}", target.display())),
        }

        match write_new_file_exclusive(target, combined.as_bytes()) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                for &i in acts {
                    record_recheck(
                        plan,
                        i,
                        ActionDisposition::SkipConflict {
                            existing: "existing AGENTS.md file".into(),
                        },
                    );
                }
                return Ok(());
            }
            Err(e) => return Err(e).with_context(|| format!("write {}", target.display())),
        }
    }

    atomic_replace(target, &combined, None)
        .with_context(|| format!("write {}", target.display()))?;
    Ok(())
}

fn apply_command_file(
    source_path: &Path,
    target_path: &Path,
    action_idx: usize,
    plan: &mut MigrationPlan,
) -> Result<()> {
    let body =
        fs::read(source_path).with_context(|| format!("read command {}", source_path.display()))?;
    let _lock = lock_for(target_path)?;
    ensure_not_symlink(target_path)?;

    if !plan.force {
        match fs::symlink_metadata(target_path) {
            Ok(_) => {
                let existing = fs::read(target_path)
                    .with_context(|| format!("read existing command {}", target_path.display()))?;
                let disp = if existing == body {
                    ActionDisposition::SkipIdentical
                } else {
                    ActionDisposition::SkipConflict {
                        existing: "existing command file".into(),
                    }
                };
                record_recheck(plan, action_idx, disp);
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat {}", target_path.display())),
        }

        match write_new_file_exclusive(target_path, &body) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                record_recheck(
                    plan,
                    action_idx,
                    ActionDisposition::SkipConflict {
                        existing: "existing command file".into(),
                    },
                );
                return Ok(());
            }
            Err(e) => {
                return Err(e).with_context(|| format!("write command {}", target_path.display()));
            }
        }
    }

    atomic_replace_bytes(target_path, &body)
        .with_context(|| format!("write command {}", target_path.display()))?;
    Ok(())
}

fn apply_skill_entry(
    src: &Path,
    dst: &Path,
    action_idx: usize,
    plan: &mut MigrationPlan,
) -> Result<()> {
    let _lock = lock_for(dst)?;
    ensure_not_symlink(dst)?;

    if !plan.force {
        match fs::symlink_metadata(dst) {
            Ok(_) => {
                record_recheck(
                    plan,
                    action_idx,
                    ActionDisposition::SkipConflict {
                        existing: "existing skill entry".into(),
                    },
                );
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("stat {}", dst.display())),
        }
    }

    match copy_skill_entry_with_mode(src, dst, plan.force) {
        Ok(()) => Ok(()),
        Err(err)
            if !plan.force
                && err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::AlreadyExists) =>
        {
            record_recheck(
                plan,
                action_idx,
                ActionDisposition::SkipConflict {
                    existing: "existing skill entry".into(),
                },
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
fn copy_skill_entry(src: &Path, dst: &Path) -> Result<()> {
    copy_skill_entry_with_mode(src, dst, true)
}

fn copy_skill_entry_with_mode(src: &Path, dst: &Path, force: bool) -> Result<()> {
    let canon_src = src
        .canonicalize()
        .with_context(|| format!("resolve skill source {}", src.display()))?;
    let parent = dst.parent().context("missing skill parent")?;
    ensure_not_symlink(parent)?;
    ensure!(
        !parent.canonicalize()?.starts_with(&canon_src),
        "skill destination inside source"
    );
    ensure_not_symlink(dst)?;

    if !force && canon_src.is_file() {
        let data = fs::read(&canon_src)
            .with_context(|| format!("read skill file {}", canon_src.display()))?;
        write_new_file_exclusive(dst, &data)?;
        return Ok(());
    }

    let stage = tempfile::tempdir_in(parent)?;
    let new = stage.path().join("new");
    if canon_src.is_file() {
        fs::copy(&canon_src, &new)?;
    } else {
        copy_dir_bounded(&canon_src, &canon_src, &new)?;
    }

    if !force {
        rename_noreplace(&new, dst)?;
        return Ok(());
    }

    let old = stage.path().join("old");
    let backed_up = match fs::rename(dst, &old) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e.into()),
    };
    if let Err(e) = fs::rename(&new, dst) {
        if backed_up && let Err(restore) = fs::rename(&old, dst) {
            let saved = stage.keep().join("old");
            anyhow::bail!(
                "install skill: {e}; restore: {restore}; original preserved at {}",
                saved.display()
            );
        }
        return Err(e.into());
    }
    Ok(())
}

fn copy_dir_bounded(boundary: &Path, src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("create {}", dst.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let path = entry.path();
        let canon = path.canonicalize()?;
        if !canon.starts_with(boundary) {
            continue;
        }
        let target = dst.join(entry.file_name());
        if canon.is_dir() {
            ensure!(
                !entry.file_type()?.is_symlink(),
                "directory symlink in skill: {}",
                path.display()
            );
            copy_dir_bounded(boundary, &canon, &target)?;
        } else if canon.is_file() {
            fs::copy(&canon, &target)
                .with_context(|| format!("copy {} to {}", canon.display(), target.display()))?;
        }
    }
    Ok(())
}

fn migration_source_roots(ctx: &MigrationContext) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(d) = ctx.claude_dir() {
        candidates.push(d);
    }
    if let Some(d) = ctx.codex_dir() {
        candidates.push(d);
    }
    if let Some(d) = ctx.pi_agent_dir() {
        candidates.push(d);
    }
    if let Some(proj) = &ctx.project_dir {
        candidates.push(proj.join(".claude"));
        candidates.push(proj.join(".codex"));
        candidates.push(proj.join(".pi"));
    }
    let mut roots = Vec::new();
    for c in candidates {
        if let Ok(canon) = c.canonicalize() {
            roots.push(canon);
        }
    }
    roots.sort();
    roots.dedup();
    roots
}

fn action_base_dir(ctx: &MigrationContext, scope: ActionScope) -> Option<PathBuf> {
    match scope {
        ActionScope::User => Some(ctx.config_dir.clone()),
        ActionScope::Project => ctx.project_dir.clone(),
    }
}

fn resolve_logical_path(path: &Path) -> Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut cur = abs.as_path();
    let mut tail = Vec::new();
    loop {
        match cur.canonicalize() {
            Ok(mut base) => {
                for comp in tail.into_iter().rev() {
                    base.push(comp);
                }
                return Ok(base);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(name) = cur.file_name() else {
                    return Ok(abs);
                };
                tail.push(name.to_os_string());
                let Some(parent) = cur.parent() else {
                    return Ok(abs);
                };
                cur = parent;
            }
            Err(e) => return Err(e).with_context(|| format!("resolve {}", cur.display())),
        }
    }
}

fn ensure_not_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            anyhow::bail!("refusing to follow symlink at {}", path.display());
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

fn check_no_source_overlap(
    target: &Path,
    source_file: Option<&Path>,
    is_dir_target: bool,
    src_roots: &[PathBuf],
) -> Result<()> {
    let resolved = resolve_logical_path(target)?;
    for sr in src_roots {
        ensure!(
            !resolved.starts_with(sr),
            "destination {} resolves inside migration source {}",
            target.display(),
            sr.display()
        );
        if is_dir_target {
            ensure!(
                !sr.starts_with(&resolved),
                "destination {} overlaps migration source {}",
                target.display(),
                sr.display()
            );
        }
    }
    if let Some(sf) = source_file
        && let Ok(canon_sf) = sf.canonicalize()
    {
        ensure!(
            resolved != canon_sf,
            "destination {} resolves to migration source file {}",
            target.display(),
            sf.display()
        );
    }
    Ok(())
}

fn validate_destination_read_only(
    ctx: &MigrationContext,
    action: &MigrationAction,
    src_roots: &[PathBuf],
) -> Result<()> {
    let target = action.target_path();
    let is_dir_target = matches!(action, MigrationAction::CopySkillDir { .. });
    if let Some(base) = action_base_dir(ctx, action.scope())
        && let Ok(rel) = target.strip_prefix(&base)
    {
        let mut cur = base;
        for comp in rel.components() {
            ensure!(
                matches!(comp, Component::Normal(_)),
                "invalid path component in destination {}",
                target.display()
            );
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    anyhow::bail!("refusing to follow symlink at {}", cur.display());
                }
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(e).with_context(|| format!("stat {}", cur.display())),
            }
        }
    } else {
        if let Some(parent) = target.parent() {
            ensure_not_symlink(parent)?;
        }
        ensure_not_symlink(target)?;
    }

    check_no_source_overlap(target, Some(action.source_path()), is_dir_target, src_roots)?;
    Ok(())
}

fn ensure_base_dir_safe(base: &Path, src_roots: &[PathBuf]) -> Result<()> {
    match fs::symlink_metadata(base) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let canon = base
                    .canonicalize()
                    .with_context(|| format!("resolve destination root {}", base.display()))?;
                for sr in src_roots {
                    ensure!(
                        !canon.starts_with(sr),
                        "destination root {} resolves inside migration source {}",
                        base.display(),
                        sr.display()
                    );
                }
                ensure!(
                    canon.is_dir(),
                    "destination root {} is not a directory",
                    base.display()
                );
            } else {
                ensure!(
                    meta.is_dir(),
                    "destination root {} is not a directory",
                    base.display()
                );
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("stat {}", base.display())),
    }

    let mut cur = base.to_path_buf();
    let mut missing = Vec::new();
    while !cur.exists() {
        ensure_not_symlink(&cur)?;
        let Some(name) = cur.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent.to_path_buf();
    }
    for name in missing.into_iter().rev() {
        cur.push(name);
        match fs::create_dir(&cur) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("create {}", cur.display())),
        }
        let meta = fs::symlink_metadata(&cur).with_context(|| format!("stat {}", cur.display()))?;
        ensure!(
            !meta.file_type().is_symlink() && meta.is_dir(),
            "refusing to traverse non-directory or symlink at {}",
            cur.display()
        );
    }
    Ok(())
}

fn ensure_target_parent_safe(
    ctx: &MigrationContext,
    scope: ActionScope,
    target: &Path,
    src_roots: &[PathBuf],
) -> Result<()> {
    check_no_source_overlap(target, None, false, src_roots)?;
    let parent = target.parent().context("missing target parent")?;

    if let Some(base) = action_base_dir(ctx, scope)
        && let Ok(rel) = parent.strip_prefix(&base)
    {
        ensure_base_dir_safe(&base, src_roots)?;
        let mut cur = base;
        for comp in rel.components() {
            ensure!(
                matches!(comp, Component::Normal(_)),
                "invalid path component in destination {}",
                target.display()
            );
            cur.push(comp);
            match fs::symlink_metadata(&cur) {
                Ok(meta) => {
                    ensure!(
                        !meta.file_type().is_symlink(),
                        "refusing to follow symlink at {}",
                        cur.display()
                    );
                    ensure!(meta.is_dir(), "expected directory at {}", cur.display());
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(err) => {
                            return Err(err).with_context(|| format!("create {}", cur.display()));
                        }
                    }
                    let meta = fs::symlink_metadata(&cur)
                        .with_context(|| format!("stat {}", cur.display()))?;
                    ensure!(
                        !meta.file_type().is_symlink() && meta.is_dir(),
                        "refusing to traverse non-directory or symlink at {}",
                        cur.display()
                    );
                }
                Err(e) => return Err(e).with_context(|| format!("stat {}", cur.display())),
            }
        }
    } else {
        ensure_base_dir_safe(parent, src_roots)?;
    }

    ensure_not_symlink(target)?;
    check_no_source_overlap(target, None, false, src_roots)?;
    Ok(())
}

fn write_new_file_exclusive(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(path)?;
    if let Err(e) = file.write_all(body).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

fn atomic_replace_bytes(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(body)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;
        let c_src = CString::new(src.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "NUL byte in source path")
        })?;
        let c_dst = CString::new(dst.as_os_str().as_bytes()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "NUL byte in destination path",
            )
        })?;
        // SAFETY: Valid NUL-terminated paths passed to Linux renameat2 syscall.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c_src.as_ptr(),
                libc::AT_FDCWD,
                c_dst.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ENOSYS) && err.raw_os_error() != Some(libc::EINVAL) {
            return Err(err);
        }
    }
    match fs::symlink_metadata(dst) {
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination already exists",
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::rename(src, dst),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrate::{Scope, plan_migration};

    #[test]
    fn apply_preserves_keys_written_after_preview() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::create_dir(dir.join(".claude"))?;
        fs::write(
            dir.join(".claude/settings.json"),
            r#"{"model":"sonnet","env":{"ANTHROPIC_API_KEY":"sk-ant-source-secret"}}"#,
        )?;
        let ctx = MigrationContext {
            home_dir: Some(dir.into()),
            config_dir: dir.into(),
            config_file: dir.join("config.toml"),
            models_file: dir.join("models.toml"),
            auth_file: dir.join("auth.json"),
            project_dir: None,
        };
        let opts = MigrationOptions {
            sources: vec![SourceKind::Claude],
            scope: Scope::User,
            force: false,
            dry_run: false,
        };
        let plan = plan_migration(&ctx, &opts)?;
        fs::write(
            &ctx.config_file,
            "schema_version = 3\ndefault_model = \"other/model\"\n",
        )?;
        let store = JsonFileCredentialStore::new(ctx.auth_file.clone());
        store.save(
            "anthropic",
            &AuthCredential::Api {
                token: "other-token".into(),
            },
        )?;
        let report = execute_plan(&ctx, plan, false)?;
        assert_eq!(report.summary.skipped_conflicts, 2);
        assert_eq!(report.plan.conflicts.len(), 2);
        assert!(
            report
                .plan
                .credential_notes
                .iter()
                .any(|n| n.kind == CredentialNoteKind::ApiKeySkippedConflict)
        );
        assert!(
            !report
                .plan
                .credential_notes
                .iter()
                .any(|n| n.kind == CredentialNoteKind::ApiKeyImported)
        );
        assert!(fs::read_to_string(&ctx.config_file)?.contains("other/model"));
        assert_eq!(
            store
                .load("anthropic")?
                .context("credential")?
                .access_token(),
            "other-token"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_skill_overwrite_preserves_original_and_cleans_stage() -> Result<()> {
        let root = tempfile::tempdir()?;
        let src = root.path().join("source");
        let dst = root.path().join("skill");
        fs::create_dir_all(src.join("nested"))?;
        fs::create_dir(&dst)?;
        fs::write(dst.join("old"), "original")?;
        fs::write(src.join("new"), "replacement")?;
        std::os::unix::fs::symlink(&src, src.join("nested/loop"))?;
        assert!(copy_skill_entry(&src, &dst).is_err());
        assert_eq!(fs::read_to_string(dst.join("old"))?, "original");
        assert!(!dst.join("new").exists());
        assert_eq!(fs::read_dir(root.path())?.count(), 2);
        fs::remove_file(src.join("nested/loop"))?;
        copy_skill_entry(&src, &dst)?;
        assert!(!dst.join("old").exists());
        assert_eq!(fs::read_to_string(dst.join("new"))?, "replacement");
        Ok(())
    }

    #[test]
    fn under_lock_provider_conflict_skips_associated_credential() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::create_dir(dir.join(".codex"))?;
        fs::write(
            dir.join(".codex/config.toml"),
            r#"
[model_providers.custom]
base_url = "https://new-endpoint.example/v1"
wire_api = "responses"
experimental_bearer_token = "sk-new-endpoint-secret"
"#,
        )?;
        let ctx = MigrationContext {
            home_dir: Some(dir.into()),
            config_dir: dir.join("hya-cfg"),
            config_file: dir.join("hya-cfg/config.toml"),
            models_file: dir.join("hya-cfg/models.toml"),
            auth_file: dir.join("hya-data/auth.json"),
            project_dir: None,
        };
        let opts = MigrationOptions {
            sources: vec![SourceKind::Codex],
            scope: Scope::User,
            force: false,
            dry_run: false,
        };
        // Plan while models.toml does not exist yet: both provider and credential plan to Apply.
        let plan = plan_migration(&ctx, &opts)?;
        // Concurrent writer creates [providers.custom] pointing to an old endpoint BEFORE apply.
        fs::create_dir_all(&ctx.config_dir)?;
        fs::write(
            &ctx.models_file,
            "schema_version = 1\n\n[providers.custom]\nkind = \"openai\"\nbase_url = \"https://old-endpoint.example/v1\"\nmodels = []\n",
        )?;

        let report = execute_plan(&ctx, plan, false)?;
        assert_eq!(report.summary.applied, 0, "{:?}", report.summary);
        assert_eq!(report.summary.skipped_conflicts, 2, "{:?}", report.summary);
        assert!(fs::read_to_string(&ctx.models_file)?.contains("https://old-endpoint.example/v1"));
        let store = JsonFileCredentialStore::new(ctx.auth_file.clone());
        assert!(
            store.load("custom")?.is_none(),
            "credential for skipped provider must not be saved under lock"
        );
        Ok(())
    }

    #[test]
    fn post_preview_created_files_are_not_overwritten_without_force() -> Result<()> {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        fs::create_dir_all(dir.join(".pi/agent/prompts"))?;
        fs::create_dir_all(dir.join(".pi/agent/skills/my-skill"))?;
        fs::write(dir.join(".pi/agent/SYSTEM.md"), "# Imported system\n")?;
        fs::write(dir.join(".pi/agent/prompts/run.md"), "imported command\n")?;
        fs::write(
            dir.join(".pi/agent/skills/my-skill/SKILL.md"),
            "imported skill\n",
        )?;

        let ctx = MigrationContext {
            home_dir: Some(dir.into()),
            config_dir: dir.join("hya-cfg"),
            config_file: dir.join("hya-cfg/config.toml"),
            models_file: dir.join("hya-cfg/models.toml"),
            auth_file: dir.join("hya-data/auth.json"),
            project_dir: None,
        };
        let opts = MigrationOptions {
            sources: vec![SourceKind::Pi],
            scope: Scope::User,
            force: false,
            dry_run: false,
        };
        let plan = plan_migration(&ctx, &opts)?;

        // Concurrent writer creates AGENTS.md, command, and skill AFTER planning.
        fs::create_dir_all(ctx.user_commands_dir())?;
        fs::create_dir_all(ctx.user_skills_dir().join("my-skill"))?;
        fs::write(ctx.user_agents_md(), "# Concurrent AGENTS\n")?;
        fs::write(
            ctx.user_commands_dir().join("run.md"),
            "concurrent command\n",
        )?;
        fs::write(
            ctx.user_skills_dir().join("my-skill/SKILL.md"),
            "concurrent skill\n",
        )?;

        let report = execute_plan(&ctx, plan, false)?;
        assert_eq!(report.summary.applied, 0, "{:?}", report.summary);
        assert_eq!(report.summary.skipped_conflicts, 3, "{:?}", report.summary);
        assert_eq!(
            fs::read_to_string(ctx.user_agents_md())?,
            "# Concurrent AGENTS\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.user_commands_dir().join("run.md"))?,
            "concurrent command\n"
        );
        assert_eq!(
            fs::read_to_string(ctx.user_skills_dir().join("my-skill/SKILL.md"))?,
            "concurrent skill\n"
        );
        Ok(())
    }
}
