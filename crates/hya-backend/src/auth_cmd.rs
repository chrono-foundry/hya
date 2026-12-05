//! `hya auth login|logout|use|list`: API-key and OAuth credential management.
//!
//! A provider id can hold several accounts, numbered from 1; requests use the
//! active one, which is the last one logged in unless `hya auth use` picks another.

use std::io::Read as _;

use crate::app::oauth::{self, OAuthLoginOptions};
use anyhow::Context as _;
use clap::Subcommand;

use crate::app::auth;
use crate::app::config;
use crate::prompt;
use crate::provider_cmd::{SyncAction, sync_running_backend};

#[derive(Subcommand, Debug)]
pub(crate) enum AuthCommand {
    /// Authenticate a provider with an API key (hidden prompt or `--api-key-stdin`)
    /// or via subscription OAuth (`--oauth <TYPE>`).
    Login {
        /// Provider id under `providers.<id>` and as a key in `auth.json`.
        provider: String,
        /// Use subscription OAuth (e.g. `hya auth login chatgpt --oauth chatgpt-plan`).
        #[arg(long = "oauth", value_name = "TYPE", conflicts_with = "api_key_stdin")]
        oauth_type: Option<String>,
        /// Sign in again to this saved account (see `hya auth list`): reuse its
        /// issued OAuth client, require the same identity, and replace it.
        /// Without it, the login is a new registration and adds an account
        /// unless the flow returns a saved registration.
        #[arg(long, value_name = "ID", requires = "oauth_type")]
        account: Option<u32>,
        /// Use a localhost callback for flows that support it (always used by
        /// `chatgpt-plan`).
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
    /// Sign out of one saved account (see `hya auth list` for ids).
    Logout {
        /// Provider id the account belongs to.
        provider: String,
        /// Account id; may be omitted when the provider has a single account.
        account: Option<u32>,
        /// Delete the account registration and its credentials.
        #[arg(long)]
        forget: bool,
    },
    /// Make a saved account the one requests to the provider use.
    Use {
        /// Provider id the account belongs to.
        provider: String,
        /// Account id (see `hya auth list`).
        account: u32,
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
            account,
            loopback,
            no_browser,
            browser,
            register_model,
            base_url,
            api_key_stdin: _,
        } => {
            let browser = (browser || no_browser).then_some(browser);
            let kinds = crate::app::provider_kinds::load_for_selection(bare, bundles, pure).await?;
            let result = oauth::login(
                OAuthLoginOptions {
                    provider: provider.clone(),
                    oauth_type: oauth_type.trim().to_string(),
                    account,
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
                "Saved OAuth credentials for provider '{}' ({}) as account {}, now active.",
                result.provider, result.oauth_type, result.account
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
            if !crate::provider::valid_provider_id(&provider) {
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
            let account = auth::save_token(&provider, &token)
                .with_context(|| format!("save token for {provider}"))?;
            println!(
                "Saved auth token for provider '{provider}' as account {account}, now active."
            );
            if config::provider_declarations()?
                .iter()
                .any(|decl| decl.id == provider)
            {
                sync_running_backend(db, &provider, SyncAction::Rebuild).await;
            }
            Ok(())
        }
        AuthCommand::Logout {
            provider,
            account,
            forget,
        } => {
            let store = auth::default_store()?;
            let accounts = store.accounts(&provider)?;
            let id = match (account, accounts.as_slice()) {
                (Some(id), _) => id,
                (None, [only]) => only.id,
                (None, []) => {
                    let saved = auth::list_tokens().context("list saved credentials")?;
                    anyhow::bail!(
                        "no saved credentials for `{provider}`; saved: {} (see `hya auth list`)",
                        if saved.is_empty() {
                            "none".to_owned()
                        } else {
                            saved.join(", ")
                        }
                    );
                }
                (None, _) => anyhow::bail!(
                    "`{provider}` has {} accounts; name one: {}",
                    accounts.len(),
                    account_choices(&provider, &accounts)
                ),
            };
            let Some(logout) = store.begin_logout(&provider, id)? else {
                anyhow::bail!(
                    "`{provider}` has no account {id}; saved: {}",
                    account_choices(&provider, &accounts)
                );
            };
            let credential = logout.credential();
            let label = credential_label(credential);
            let kinds = if credential.oauth().is_some() {
                crate::app::provider_kinds::load_for_selection(bare, bundles, pure)
                    .await
                    .ok()
            } else {
                None
            };
            if let Some(warning) = oauth::logout(logout, forget, kinds.as_deref()).await? {
                eprintln!("hya: `{provider}` account {id}: {warning}");
            }
            println!("Logged out `{provider}` account {id} ({label}).");
            if let Some(active) = store.accounts(&provider)?.into_iter().find(|a| a.active) {
                println!(
                    "`{provider}` now uses account {} ({}).",
                    active.id,
                    credential_label(&active.credential)
                );
            }
            if config::provider_declarations()?
                .iter()
                .any(|decl| decl.id == provider)
            {
                sync_running_backend(db, &provider, SyncAction::Rebuild).await;
            }
            Ok(())
        }
        AuthCommand::Use { provider, account } => {
            let store = auth::default_store()?;
            if !store.activate(&provider, account)? {
                anyhow::bail!(
                    "`{provider}` has no account {account}; saved: {}",
                    account_choices(&provider, &store.accounts(&provider)?)
                );
            }
            println!("`{provider}` now uses account {account}.");
            if config::provider_declarations()?
                .iter()
                .any(|decl| decl.id == provider)
            {
                sync_running_backend(db, &provider, SyncAction::Rebuild).await;
            }
            Ok(())
        }
        AuthCommand::List { provider, json } => list(provider.as_deref(), json),
    }
}

/// `oauth chatgpt-plan, me@example.com` or `api key`.
fn credential_label(credential: &auth::AuthCredential) -> String {
    let (oauth_type, identity, state) = match credential {
        auth::AuthCredential::OAuth(oauth) => (
            &oauth.oauth_type,
            oauth
                .id_token
                .as_deref()
                .and_then(oauth::id_token_email)
                .or_else(|| oauth.account_id.clone()),
            "",
        ),
        auth::AuthCredential::SignedOut(account) => (
            &account.oauth_type,
            account.email.clone().or_else(|| account.account_id.clone()),
            ", signed out",
        ),
        auth::AuthCredential::Api { .. } => return "api key".into(),
    };
    match identity {
        Some(account) => format!("oauth {oauth_type}, {account}{state}"),
        None => format!("oauth {oauth_type}{state}"),
    }
}

/// `1 (oauth chatgpt-plan, a@example.com), 2 (…)` with a usage hint.
fn account_choices(provider: &str, accounts: &[auth::SavedAccount]) -> String {
    let listed: Vec<String> = accounts
        .iter()
        .map(|account| format!("{} ({})", account.id, credential_label(&account.credential)))
        .collect();
    format!("{} (`hya auth logout {provider} <id>`)", listed.join(", "))
}

fn status_label(status: &oauth::OAuthStatus) -> String {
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
    // Configured providers in config order, then ids that only have credentials.
    let mut ids: Vec<&str> = declared.iter().map(|decl| decl.id.as_str()).collect();
    for status in &saved {
        if !ids.contains(&status.provider.as_str()) {
            ids.push(&status.provider);
        }
    }
    let rows: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let decl = declared.iter().find(|decl| decl.id == id);
            let accounts: Vec<_> = saved.iter().filter(|s| s.provider == id).collect();
            (id, decl, accounts)
        })
        .collect();
    if json {
        let rows: Vec<serde_json::Value> = rows
            .iter()
            .map(|(id, decl, accounts)| {
                serde_json::json!({
                    "provider": id,
                    "provider_kind": decl.map(|decl| &decl.kind),
                    "config_api_key": decl.is_some_and(|decl| decl.inline_api_key),
                    "accounts": accounts.iter().map(|s| serde_json::json!({
                        "id": s.account,
                        "active": s.active,
                        "signed_in": s.signed_in,
                        "credential": s.kind,
                        "oauth_type": s.oauth_type,
                        "account_id": s.account_id,
                        "email": s.email,
                        "expires_at": s.expires_at,
                        "expired": s.expired,
                    })).collect::<Vec<_>>(),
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
    for (id, decl, accounts) in rows {
        let kind = decl.map_or("(not in models.toml)", |decl| decl.kind.as_str());
        match (accounts.is_empty(), decl) {
            (false, _) => println!("{id}  {kind}"),
            (true, Some(decl)) if decl.inline_api_key => println!("{id}  {kind}  config api_key"),
            (true, _) => println!("{id}  {kind}  not logged in"),
        }
        for status in accounts {
            print!(
                "  {} {}  {}",
                if status.active { '*' } else { ' ' },
                status.account,
                status_label(status)
            );
            if !status.signed_in {
                print!("  signed out");
            } else if let Some(oauth_type) = &status.oauth_type {
                let exp = status.expires_at.as_deref().unwrap_or("?");
                print!("  expires={exp}");
                if status.expired {
                    print!("  EXPIRED (re-login: hya auth login {id} --oauth {oauth_type})");
                }
            }
            println!();
        }
    }
    println!("* = active account. Switch with `hya auth use <provider> <id>`.");
    Ok(())
}
