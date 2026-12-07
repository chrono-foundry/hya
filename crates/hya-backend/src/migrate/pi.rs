//! Pi coding agent configuration migration adapter.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde_json::{Map, Value};

use super::MigrationAdapter;
use super::plan::{
    ActionScope, CredentialNote, CredentialNoteKind, MigratedModelEntry, MigratedProvider,
    MigrationAction, MigrationContext, Scope, SecretClassification, SourceDiscovery, SourceKind,
    UnsupportedItem, classify_api_key, collect_markdown_files, collect_skill_entries,
    has_markdown_entry_shallow, has_skill_entry_shallow, is_allowed_literal_header_name,
    is_hya_secret_ref, normalize_env_placeholder, relative_path_display, validate_migration_url,
};
use crate::app::config;
use crate::provider::{ReasoningEffort, SecretString, valid_provider_id};

pub(crate) struct PiAdapter;

impl MigrationAdapter for PiAdapter {
    fn source(&self) -> SourceKind {
        SourceKind::Pi
    }

    fn display_name(&self) -> &'static str {
        SourceKind::Pi.display_name()
    }

    fn detect(&self, ctx: &MigrationContext) -> Vec<PathBuf> {
        let mut files = Vec::new();
        if let Some(dir) = ctx.pi_agent_dir() {
            for rel in [
                "settings.json",
                "models.json",
                "auth.json",
                "SYSTEM.md",
                "AGENTS.md",
            ] {
                let p = dir.join(rel);
                if p.is_file() {
                    files.push(p);
                }
            }
            if has_skill_entry_shallow(&dir.join("skills")) {
                files.push(dir.join("skills"));
            }
            if has_markdown_entry_shallow(&dir.join("prompts")) {
                files.push(dir.join("prompts"));
            }
        }
        if let Some(proj) = &ctx.project_dir {
            let pi_dir = proj.join(".pi");
            for rel in ["settings.json", "models.json", "SYSTEM.md"] {
                let p = pi_dir.join(rel);
                if p.is_file() {
                    files.push(p);
                }
            }
            if has_skill_entry_shallow(&pi_dir.join("skills")) {
                files.push(pi_dir.join("skills"));
            }
            if has_markdown_entry_shallow(&pi_dir.join("prompts")) {
                files.push(pi_dir.join("prompts"));
            }
        }
        files
    }

    fn inspect(&self, ctx: &MigrationContext, scope: Scope) -> Result<SourceDiscovery> {
        let mut out = SourceDiscovery::default();

        if scope.includes_user()
            && let Some(dir) = ctx.pi_agent_dir()
        {
            inspect_user(ctx, &dir, &mut out);
        }

        if scope.includes_project()
            && let Some(proj) = &ctx.project_dir
        {
            inspect_project(ctx, proj, &mut out);
        }

        Ok(out)
    }
}

fn read_json_object(path: &Path, out: &mut SourceDiscovery) -> Option<Map<String, Value>> {
    if !path.is_file() {
        return None;
    }
    out.files.push(path.to_path_buf());
    let raw = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: path.to_path_buf(),
                item: path
                    .file_name()
                    .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned()),
                reason: format!("failed to read file: {e}"),
                hint: None,
            });
            return None;
        }
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(m)) => Some(m),
        Ok(_) => {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: path.to_path_buf(),
                item: "root".into(),
                reason: "expected a JSON object".into(),
                hint: None,
            });
            None
        }
        Err(e) => {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: path.to_path_buf(),
                item: "json".into(),
                reason: format!("invalid JSON: {e}"),
                hint: None,
            });
            None
        }
    }
}

fn inspect_user(ctx: &MigrationContext, pi_dir: &Path, out: &mut SourceDiscovery) {
    let settings_path = pi_dir.join("settings.json");
    if let Some(obj) = read_json_object(&settings_path, out) {
        parse_pi_settings(
            &obj,
            ActionScope::User,
            &settings_path,
            &ctx.config_file,
            out,
        );
    }

    let models_path = pi_dir.join("models.json");
    if let Some(obj) = read_json_object(&models_path, out) {
        parse_pi_models(ctx, &obj, &models_path, out);
    }

    let auth_path = pi_dir.join("auth.json");
    if let Some(obj) = read_json_object(&auth_path, out) {
        parse_pi_auth(ctx, &obj, &auth_path, out);
    }

    for (filename, label) in [
        ("SYSTEM.md", "Pi SYSTEM.md"),
        ("AGENTS.md", "Pi user AGENTS.md"),
    ] {
        let p = pi_dir.join(filename);
        if p.is_file() {
            out.files.push(p.clone());
            if let Ok(content) = std::fs::read_to_string(&p)
                && !content.trim().is_empty()
            {
                out.actions.push(MigrationAction::MergeContextMarkdown {
                    scope: ActionScope::User,
                    source: SourceKind::Pi,
                    source_path: p,
                    target_path: ctx.user_agents_md(),
                    source_label: label.into(),
                    content,
                });
            }
        }
    }

    for (name, src) in collect_skill_entries(&pi_dir.join("skills")) {
        out.files.push(src.clone());
        out.actions.push(MigrationAction::CopySkillDir {
            scope: ActionScope::User,
            source: SourceKind::Pi,
            source_path: src,
            target_path: ctx.user_skills_dir().join(&name),
            name,
        });
    }

    for (rel, src) in collect_markdown_files(&pi_dir.join("prompts")) {
        out.files.push(src.clone());
        let name = relative_path_display(&rel);
        out.actions.push(MigrationAction::CopyCommandFile {
            scope: ActionScope::User,
            source: SourceKind::Pi,
            source_path: src,
            target_path: ctx.user_commands_dir().join(&rel),
            name,
        });
    }
}

fn inspect_project(ctx: &MigrationContext, proj: &Path, out: &mut SourceDiscovery) {
    let pi_dir = proj.join(".pi");
    if !pi_dir.is_dir() {
        return;
    }

    if let Some(target_cfg) = ctx.project_config_file() {
        let settings_path = pi_dir.join("settings.json");
        if let Some(obj) = read_json_object(&settings_path, out) {
            parse_pi_settings(&obj, ActionScope::Project, &settings_path, &target_cfg, out);
        }
    }

    let proj_models = pi_dir.join("models.json");
    if proj_models.is_file() {
        out.files.push(proj_models.clone());
        out.unsupported.push(UnsupportedItem {
            source: SourceKind::Pi,
            source_path: proj_models,
            item: ".pi/models.json".into(),
            reason: "provider declarations are user-level in Hya `models.toml`".into(),
            hint: Some("Move custom providers into `~/.config/hya/models.toml`.".into()),
        });
    }

    if let Some(target_agents) = ctx.project_agents_md() {
        let sys_md = pi_dir.join("SYSTEM.md");
        if sys_md.is_file() {
            out.files.push(sys_md.clone());
            if let Ok(content) = std::fs::read_to_string(&sys_md)
                && !content.trim().is_empty()
            {
                out.actions.push(MigrationAction::MergeContextMarkdown {
                    scope: ActionScope::Project,
                    source: SourceKind::Pi,
                    source_path: sys_md,
                    target_path: target_agents,
                    source_label: "Pi .pi/SYSTEM.md".into(),
                    content,
                });
            }
        }
    }

    if let Some(target_skills) = ctx.project_skills_dir() {
        for (name, src) in collect_skill_entries(&pi_dir.join("skills")) {
            out.files.push(src.clone());
            out.actions.push(MigrationAction::CopySkillDir {
                scope: ActionScope::Project,
                source: SourceKind::Pi,
                source_path: src,
                target_path: target_skills.join(&name),
                name,
            });
        }
    }

    if let Some(target_cmds) = ctx.project_commands_dir() {
        for (rel, src) in collect_markdown_files(&pi_dir.join("prompts")) {
            out.files.push(src.clone());
            let name = relative_path_display(&rel);
            out.actions.push(MigrationAction::CopyCommandFile {
                scope: ActionScope::Project,
                source: SourceKind::Pi,
                source_path: src,
                target_path: target_cmds.join(&rel),
                name,
            });
        }
    }
}

fn parse_pi_settings(
    obj: &Map<String, Value>,
    scope: ActionScope,
    source_path: &Path,
    target_cfg: &Path,
    out: &mut SourceDiscovery,
) {
    let provider = obj
        .get("defaultProvider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let model = obj
        .get("defaultModel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(m) = model {
        let resolved = if m.contains('/') {
            Some(m.to_owned())
        } else if let Some(p) = provider {
            Some(format!("{p}/{m}"))
        } else {
            infer_pi_model_provider(m).map(|p| format!("{p}/{m}"))
        };
        match resolved {
            Some(full) => out.actions.push(MigrationAction::SetDefaultModel {
                scope,
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: target_cfg.to_path_buf(),
                model: full,
            }),
            None => out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                item: format!("defaultModel = \"{m}\""),
                reason: "could not determine provider prefix without `defaultProvider`".into(),
                hint: Some("Set with `hya model default <provider>/<model>`.".into()),
            }),
        }
    }

    if let Some(thinking) = obj
        .get("defaultThinkingLevel")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match ReasoningEffort::parse(thinking) {
            Some(parsed) => out.actions.push(MigrationAction::SetReasoning {
                scope,
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: target_cfg.to_path_buf(),
                effort: parsed.as_str().to_owned(),
            }),
            None => out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                item: format!("defaultThinkingLevel = \"{thinking}\""),
                reason: "unrecognized thinking level".into(),
                hint: Some("Hya supports: none, minimal, low, medium, high, xhigh, max.".into()),
            }),
        }
    }

    const UNSUPPORTED_SETTINGS: &[(&str, &str, Option<&str>)] = &[
        (
            "theme",
            "Pi TUI themes differ from Hya `tui.toml` themes",
            Some("Configure themes in `~/.config/hya/tui.toml`."),
        ),
        (
            "extensions",
            "Pi JS extensions are not directly compatible with Hya",
            Some("See Hya plugins and bundles (`hya bundle search`)."),
        ),
        (
            "packages",
            "Pi packages are not directly compatible with Hya",
            Some("Install Hya bundles with `hya bundle install`."),
        ),
        (
            "keybindings",
            "Pi keybindings differ from Hya `tui.toml` shortcuts",
            Some("Configure shortcuts in `~/.config/hya/tui.toml`."),
        ),
        (
            "compaction",
            "Pi compaction thresholds map to Hya `[context]` settings",
            Some("Tune compaction under `[context]` in `config.toml`."),
        ),
    ];
    for (k, reason, hint) in UNSUPPORTED_SETTINGS {
        if obj.get(*k).is_some_and(|v| !v.is_null()) {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                item: (*k).to_owned(),
                reason: (*reason).to_owned(),
                hint: hint.map(str::to_owned),
            });
        }
    }
}

fn infer_pi_model_provider(model: &str) -> Option<&'static str> {
    let lower = model.to_ascii_lowercase();
    if lower.starts_with("claude-") {
        Some("anthropic")
    } else if lower.starts_with("gpt-")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
    {
        Some("openai")
    } else if lower.starts_with("gemini-") {
        Some("google")
    } else {
        None
    }
}

pub(crate) fn map_pi_api_kind(api: &str) -> Option<&'static str> {
    match api.trim().to_ascii_lowercase().as_str() {
        "anthropic-messages" | "anthropic" => Some("anthropic"),
        "openai-completions" | "openai" => Some("openai"),
        "openai-responses" | "openai-codex-responses" | "openai-response" => {
            Some("openai-response")
        }
        "google-generative-ai" | "google-vertex" | "google" => Some("google"),
        _ => None,
    }
}

fn parse_pi_models(
    ctx: &MigrationContext,
    obj: &Map<String, Value>,
    source_path: &Path,
    out: &mut SourceDiscovery,
) {
    let Some(providers) = obj.get("providers").and_then(Value::as_object) else {
        return;
    };

    for (id, val) in providers {
        let Some(p) = val.as_object() else { continue };
        if !valid_provider_id(id) {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                item: format!("providers.{id}"),
                reason: "invalid Hya provider identifier".into(),
                hint: Some("Use ASCII letters, digits, `-`, and `_` (<= 64 chars).".into()),
            });
            continue;
        }

        let preset = config::provider_preset(id);
        let raw_api = p
            .get("api")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let kind = match raw_api {
            Some(api) => match map_pi_api_kind(api) {
                Some(k) => k.to_owned(),
                None => {
                    out.unsupported.push(UnsupportedItem {
                        source: SourceKind::Pi,
                        source_path: source_path.to_path_buf(),
                        item: format!("providers.{id}.api = \"{api}\""),
                        reason: "unsupported Pi provider API kind".into(),
                        hint: Some(
                            "Hya supports `anthropic`, `openai`, `openai-response`, and `google`."
                                .into(),
                        ),
                    });
                    continue;
                }
            },
            None => match preset {
                Some((k, _, _)) => k.to_owned(),
                None => {
                    out.unsupported.push(UnsupportedItem {
                        source: SourceKind::Pi,
                        source_path: source_path.to_path_buf(),
                        item: format!("providers.{id}"),
                        reason: "custom provider is missing `api`".into(),
                        hint: None,
                    });
                    continue;
                }
            },
        };

        let base_url = match p
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(u) => match validate_migration_url(u) {
                Ok(()) => Some(u.to_owned()),
                Err(e) => {
                    out.unsupported.push(UnsupportedItem {
                        source: SourceKind::Pi,
                        source_path: source_path.to_path_buf(),
                        item: format!("providers.{id}.baseUrl"),
                        reason: e,
                        hint: None,
                    });
                    continue;
                }
            },
            None => preset.map(|(_, u, _)| u.to_owned()),
        };

        if base_url.is_none() {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                item: format!("providers.{id}"),
                reason: "custom provider is missing `baseUrl`".into(),
                hint: None,
            });
            continue;
        }

        let mut api_key_ref = None;
        let mut pending_literal_token: Option<SecretString> = None;
        if let Some(raw_key) = p
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match classify_api_key(raw_key, true) {
                SecretClassification::Ref(r) => {
                    out.credential_notes.push(CredentialNote {
                        source: SourceKind::Pi,
                        source_path: source_path.to_path_buf(),
                        provider_id: id.clone(),
                        kind: CredentialNoteKind::EnvVarPreserved,
                        message: format!("preserved secret reference `{r}` in models.toml"),
                        hint: None,
                    });
                    api_key_ref = Some(r);
                }
                SecretClassification::ShellCommand => {
                    out.unsupported.push(UnsupportedItem {
                        source: SourceKind::Pi,
                        source_path: source_path.to_path_buf(),
                        item: format!("providers.{id}.apiKey"),
                        reason: "Pi `!command` shell API key helpers are not supported in Hya"
                            .into(),
                        hint: Some(format!(
                            "Store the key with `hya auth login {id} --api-key-stdin` or use `{{env:VAR}}`."
                        )),
                    });
                }
                SecretClassification::Literal(secret) => {
                    pending_literal_token = Some(SecretString::new(secret));
                }
            }
        }

        let mut headers = BTreeMap::new();
        if let Some(h) = p.get("headers").and_then(Value::as_object) {
            for (k, v) in h {
                if let Some(s) = v.as_str() {
                    let normalized = normalize_env_placeholder(s, false);
                    if !is_hya_secret_ref(&normalized) && !is_allowed_literal_header_name(k) {
                        out.unsupported.push(UnsupportedItem {
                            source: SourceKind::Pi,
                            source_path: source_path.to_path_buf(),
                            item: format!("providers.{id}.headers.{k}"),
                            reason: "literal header value omitted to keep potential secrets out of models.toml"
                                .into(),
                            hint: Some(
                                "Use an `{env:VAR}` or `{file:...}` secret reference in `models.toml` instead."
                                    .into(),
                            ),
                        });
                        continue;
                    }
                    headers.insert(k.clone(), normalized);
                }
            }
        }

        let mut models = Vec::new();
        if let Some(arr) = p.get("models").and_then(Value::as_array) {
            for item in arr {
                if let Some(mid) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    models.push(MigratedModelEntry {
                        id: mid.to_owned(),
                        ..Default::default()
                    });
                } else if let Some(mo) = item.as_object()
                    && let Some(mid) = mo
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    let display_name = mo
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                        .map(str::to_owned);
                    let context_limit = mo
                        .get("contextWindow")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n > 0);
                    let mut output_limit = mo
                        .get("maxTokens")
                        .and_then(Value::as_u64)
                        .and_then(|n| u32::try_from(n).ok())
                        .filter(|&n| n > 0);
                    if let (Some(c), Some(o)) = (context_limit, output_limit)
                        && o > c
                    {
                        output_limit = None;
                    }
                    let reasoning = mo.get("reasoning").and_then(Value::as_bool);
                    models.push(MigratedModelEntry {
                        id: mid.to_owned(),
                        display_name,
                        context_limit,
                        output_limit,
                        reasoning,
                    });
                }
            }
        }

        out.actions.push(MigrationAction::UpsertProvider {
            source: SourceKind::Pi,
            source_path: source_path.to_path_buf(),
            target_path: ctx.models_file.clone(),
            provider: MigratedProvider {
                id: id.clone(),
                kind,
                base_url,
                api_key_ref,
                headers,
                models,
            },
        });
        if let Some(token) = pending_literal_token {
            out.actions.push(MigrationAction::SaveCredential {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: ctx.auth_file.clone(),
                provider_id: id.clone(),
                token,
                note: "from Pi models.json literal apiKey".into(),
                requires_provider_route: true,
            });
        }
    }
}

fn parse_pi_auth(
    ctx: &MigrationContext,
    obj: &Map<String, Value>,
    source_path: &Path,
    out: &mut SourceDiscovery,
) {
    for (provider_id, val) in obj {
        if !valid_provider_id(provider_id) {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                item: format!("auth.{provider_id}"),
                reason: "invalid Hya provider identifier".into(),
                hint: None,
            });
            continue;
        }
        if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            import_pi_auth_key(ctx, provider_id, s, source_path, out);
            continue;
        }
        let Some(entry) = val.as_object() else {
            continue;
        };
        let entry_type = entry
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match entry_type {
            "api_key" => {
                if let Some(raw_key) = entry
                    .get("key")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    import_pi_auth_key(ctx, provider_id, raw_key, source_path, out);
                }
            }
            "oauth" => {
                let hint = if matches!(provider_id.as_str(), "openai-codex" | "openai") {
                    "Run `hya auth login openai --oauth chatgpt-plan`.".to_owned()
                } else {
                    format!("Run `hya auth login {provider_id}` to authenticate in Hya.")
                };
                out.credential_notes.push(CredentialNote {
                    source: SourceKind::Pi,
                    source_path: source_path.to_path_buf(),
                    provider_id: provider_id.clone(),
                    kind: CredentialNoteKind::OAuthHint,
                    message: "Pi OAuth credential skipped (raw OAuth tokens are not copied)".into(),
                    hint: Some(hint.clone()),
                });
                out.unsupported.push(UnsupportedItem {
                    source: SourceKind::Pi,
                    source_path: source_path.to_path_buf(),
                    item: format!("auth.{provider_id} (oauth)"),
                    reason: "OAuth session tokens from Pi are intentionally not copied".into(),
                    hint: Some(hint),
                });
            }
            other => {
                out.unsupported.push(UnsupportedItem {
                    source: SourceKind::Pi,
                    source_path: source_path.to_path_buf(),
                    item: format!("auth.{provider_id}"),
                    reason: format!("unrecognized Pi auth entry type `{other}`"),
                    hint: Some(format!("Authenticate via `hya auth login {provider_id}`.")),
                });
            }
        }
    }
}

fn import_pi_auth_key(
    ctx: &MigrationContext,
    provider_id: &str,
    raw_key: &str,
    source_path: &Path,
    out: &mut SourceDiscovery,
) {
    match classify_api_key(raw_key, true) {
        SecretClassification::Ref(r) => {
            out.credential_notes.push(CredentialNote {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                provider_id: provider_id.to_owned(),
                kind: CredentialNoteKind::EnvVarPreserved,
                message: format!(
                    "API key references `{r}`; ensure that environment variable is set"
                ),
                hint: None,
            });
        }
        SecretClassification::ShellCommand => {
            out.unsupported.push(UnsupportedItem {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                item: format!("auth.{provider_id}"),
                reason: "Pi `!command` shell key helpers are not supported in Hya".into(),
                hint: Some(format!(
                    "Store the key with `hya auth login {provider_id} --api-key-stdin`."
                )),
            });
        }
        SecretClassification::Literal(secret) => {
            out.actions.push(MigrationAction::SaveCredential {
                source: SourceKind::Pi,
                source_path: source_path.to_path_buf(),
                target_path: ctx.auth_file.clone(),
                provider_id: provider_id.to_owned(),
                token: SecretString::new(secret),
                note: "from Pi auth.json".into(),
                requires_provider_route: false,
            });
        }
    }
}
