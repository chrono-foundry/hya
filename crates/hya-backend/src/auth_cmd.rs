//! `hya auth login|logout|list`: unified API-key and OAuth credential management.

use std::io::Read as _;

use anyhow::Context as _;
use clap::Subcommand;
use hya_app::oauth::{self, OAuthLoginOptions};

use crate::provider_cmd::{SyncAction, sync_running_backend};
use crate::{auth, config, prompt};

#[derive(Subcommand, Debug)]
pub(crate) enum AuthCommand {
    /// Authenticate a provider with an API key (hidden prompt or `--api-key-stdin`)
    /// or via subscription OAuth (`--oauth <TYPE>`).
    Login {
        /// Provider id under `providers.<id>` and as a key in `auth.json`.
        provider: String,
        /// Use subscription OAuth login flow (e.g. `openai-codex` or `grok-build`).
        #[arg(long = "oauth", value_name = "TYPE", conflicts_with = "api_key_stdin")]
        oauth_type: Option<String>,
        /// Use a localhost callback instead of the OAuth type's default flow
        /// (`openai-codex`: PKCE instead of device code).
        #[arg(long, requires = "oauth_type")]
        loopback: bool,
        /// Print the verification URL without opening a browser.
        #[arg(long, requires = "oauth_type", conflicts_with = "browser")]
        no_browser: bool,
        /// Open a system browser for the verification / authorize URL.
        #[arg(long, requires = "oauth_type", conflicts_with = "no_browser")]
        browser: bool,
        /// Model id to register on the provider during OAuth setup (default depends on type).
        #[arg(
            long = "register-model",
            value_name = "MODEL_ID",
            requires = "oauth_type"
        )]
        register_model: Option<String>,
        /// Override the inference base URL during OAuth setup (defaults depend on type).
        #[arg(long, value_name = "URL", requires = "oauth_type")]
        base_url: Option<String>,
        /// Read the static API key from stdin instead of prompting interactively.
        #[arg(long = "api-key-stdin", conflicts_with = "oauth_type")]
        api_key_stdin: bool,
    },
    /// Delete the saved credential (API key or OAuth account) of one provider id.
    Logout {
        /// Provider id whose saved credential to remove (see `hya auth list`).
        provider: String,
    },
    /// List configured providers and saved credentials: credential type,
    /// OAuth account and expiry (no secrets).
    #[command(visible_alias = "status")]
    List {
        /// Optional provider id filter.
        provider: Option<String>,
        /// Emit status as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub(crate) async fn run(
    command: AuthCommand,
    db: &str,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<()> {
    match command {
        AuthCommand::Login {
            provider,
            oauth_type: Some(oauth_type),
            loopback,
            no_browser,
            browser,
            register_model,
            base_url,
            api_key_stdin: _,
        } => {
            let browser = (browser || no_browser).then_some(browser);
            let kinds = hya_app::provider_kinds::load_for_selection(bare, bundles, pure).await?;
            let result = oauth::login(
                OAuthLoginOptions {
                    provider: provider.clone(),
                    oauth_type: oauth_type.trim().to_string(),
                    loopback,
                    browser,
                    model: register_model,
                    base_url,
                    auth_dir: None,
                    config_path: None,
                    timeout: std::time::Duration::from_secs(600),
                },
                &kinds,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Saved OAuth credentials for provider '{}' ({}).",
                result.provider, result.oauth_type
            );
            println!("  auth:   {}", result.auth_path.display());
            println!(
                "  config: {} (kind: {}, base_url: {})",
                result.config_path.display(),
                result.kind,
                result.base_url
            );
            if result.models_from_catalog {
                println!(
                    "  catalog preview: {} models (preferred {}/{})",
                    result.models.len(),
                    result.provider,
                    result.model
                );
                for id in &result.models {
                    println!("    - {id}");
                }
            } else {
                println!("  models: discovered on next startup; no guessed model was written");
            }
            sync_running_backend(db, &result.provider, SyncAction::Rebuild).await;
            Ok(())
        }
        AuthCommand::Login {
            provider,
            oauth_type: None,
            api_key_stdin,
            ..
        } => {
            if !hya_provider::valid_provider_id(&provider) {
                anyhow::bail!("invalid provider id `{provider}`: use letters, digits, `-`, or `_`");
            }
            let token = if api_key_stdin {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .context("read API key from stdin")?;
                let trimmed = buf.trim().to_string();
                anyhow::ensure!(!trimmed.is_empty(), "empty API key on stdin");
                trimmed
            } else {
                let entered = prompt::ask(
                    &format!("API key for `{provider}` (input hidden): "),
                    true,
                )?
                .with_context(
                    || "no API key on stdin; pass `--api-key-stdin` when running non-interactively",
                )?;
                let trimmed = entered.trim().to_string();
                anyhow::ensure!(!trimmed.is_empty(), "API key must not be empty");
                trimmed
            };
            auth::save_token(&provider, &token)
                .with_context(|| format!("save token for {provider}"))?;
            println!("Saved auth token for provider '{provider}'.");
            if config::provider_declarations()?
                .iter()
                .any(|decl| decl.id == provider)
            {
                sync_running_backend(db, &provider, SyncAction::Rebuild).await;
            }
            Ok(())
        }
        AuthCommand::Logout { provider } => {
            let dir = auth::auth_dir().ok_or_else(|| {
                anyhow::anyhow!("no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)")
            })?;
            let Some(status) = oauth::oauth_status_in(&dir, Some(&provider))
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .pop()
            else {
                let saved = auth::list_tokens().context("list saved credentials")?;
                anyhow::bail!(
                    "no saved credentials for `{provider}`; saved: {} (see `hya auth list`)",
                    if saved.is_empty() {
                        "none".to_owned()
                    } else {
                        saved.join(", ")
                    }
                );
            };
            auth::remove_token(&provider)
                .with_context(|| format!("remove saved credentials for `{provider}`"))?;
            println!("Logged out `{provider}` ({}).", credential_label(&status));
            if config::provider_declarations()?
                .iter()
                .any(|decl| decl.id == provider)
            {
                sync_running_backend(db, &provider, SyncAction::DropKey).await;
            }
            Ok(())
        }
        AuthCommand::List { provider, json } => list(provider.as_deref(), json),
    }
}

/// `oauth chatgpt-plan, me@example.com` or `api key`.
fn credential_label(status: &oauth::OAuthStatus) -> String {
    match &status.oauth_type {
        Some(oauth_type) => match status.email.as_ref().or(status.account_id.as_ref()) {
            Some(account) => format!("oauth {oauth_type}, {account}"),
            None => format!("oauth {oauth_type}"),
        },
        None => "api key".to_owned(),
    }
}

fn list(provider: Option<&str>, json: bool) -> anyhow::Result<()> {
    let dir = auth::auth_dir().ok_or_else(|| {
        anyhow::anyhow!("no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)")
    })?;
    let saved = oauth::oauth_status_in(&dir, provider).map_err(|e| anyhow::anyhow!("{e}"))?;
    let declared: Vec<_> = config::provider_declarations()?
        .into_iter()
        .filter(|decl| provider.is_none_or(|id| decl.id == id))
        .collect();
    // Configured providers in config order, then credentials for unconfigured ids.
    let mut rows: Vec<_> = declared
        .iter()
        .map(|decl| {
            let status = saved.iter().find(|status| status.provider == decl.id);
            (decl.id.as_str(), Some(decl), status)
        })
        .collect();
    rows.extend(
        saved
            .iter()
            .filter(|status| !declared.iter().any(|decl| decl.id == status.provider))
            .map(|status| (status.provider.as_str(), None, Some(status))),
    );
    if json {
        let rows: Vec<serde_json::Value> = rows
            .iter()
            .map(|(id, decl, status)| {
                serde_json::json!({
                    "provider": id,
                    "provider_kind": decl.map(|decl| &decl.kind),
                    "credential": match (status, decl) {
                        (Some(status), _) => status.kind.as_str(),
                        (None, Some(decl)) if decl.inline_api_key => "config",
                        (None, _) => "none",
                    },
                    "oauth_type": status.and_then(|s| s.oauth_type.as_ref()),
                    "account_id": status.and_then(|s| s.account_id.as_ref()),
                    "email": status.and_then(|s| s.email.as_ref()),
                    "expires_at": status.and_then(|s| s.expires_at.as_ref()),
                    "expired": status.is_some_and(|s| s.expired),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No providers configured and no credentials saved.");
        println!("Log in with `hya auth login <provider> [--oauth <type>]`.");
        return Ok(());
    }
    for (id, decl, status) in rows {
        let kind = decl.map_or("(not in models.toml)", |decl| decl.kind.as_str());
        let credential = match (status, decl) {
            (Some(status), _) => credential_label(status),
            (None, Some(decl)) if decl.inline_api_key => "config api_key".to_owned(),
            (None, _) => "not logged in".to_owned(),
        };
        print!("{id}  {kind}  {credential}");
        if let Some(status) = status.filter(|status| status.oauth_type.is_some()) {
            let exp = status.expires_at.as_deref().unwrap_or("?");
            print!(
                "  expires={exp}  status={}",
                if status.expired { "EXPIRED" } else { "ok" }
            );
        }
        println!();
        if let Some(status) = status.filter(|status| status.expired) {
            println!(
                "  re-login: hya auth login {id} --oauth {}",
                status.oauth_type.as_deref().unwrap_or_default()
            );
        }
    }
    Ok(())
}
