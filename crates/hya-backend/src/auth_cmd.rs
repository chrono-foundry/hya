//! `hya auth login|logout|status`: unified API-key and OAuth credential management.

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
    /// Delete a provider's saved credential (`auth.json`, API key or OAuth).
    Logout {
        /// Provider id whose saved credential to remove.
        provider: String,
    },
    /// Show saved authentication credentials and OAuth expiry (no secrets).
    Status {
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
            if !auth::remove_token(&provider)
                .with_context(|| format!("remove saved credentials for `{provider}`"))?
            {
                anyhow::bail!("no saved credentials for `{provider}`");
            }
            println!("Removed saved credentials for `{provider}`.");
            if config::provider_declarations()?
                .iter()
                .any(|decl| decl.id == provider)
            {
                sync_running_backend(db, &provider, SyncAction::DropKey).await;
            }
            Ok(())
        }
        AuthCommand::Status { provider, json } => {
            let dir = auth::auth_dir().ok_or_else(|| {
                anyhow::anyhow!("no Hya data directory (set HYA_HOME, XDG_DATA_HOME, or HOME)")
            })?;
            let statuses = oauth::oauth_status_in(&dir, provider.as_deref())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if json {
                let rows: Vec<serde_json::Value> = statuses
                    .iter()
                    .map(|status| {
                        serde_json::json!({
                            "provider": status.provider,
                            "kind": status.kind,
                            "oauth_type": status.oauth_type,
                            "expires_at": status.expires_at,
                            "expired": status.expired,
                            "account_id": status.account_id,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            if statuses.is_empty() {
                println!("no auth credentials saved");
                return Ok(());
            }
            for status in statuses {
                match status.oauth_type.as_deref() {
                    Some(oauth_type) => {
                        let state = if status.expired { "EXPIRED" } else { "ok" };
                        let exp = status.expires_at.as_deref().unwrap_or("?");
                        print!(
                            "{}  oauth={}  expires={}  status={state}",
                            status.provider, oauth_type, exp
                        );
                        if let Some(account) = status.account_id.as_deref() {
                            print!("  account={account}");
                        }
                        println!();
                        if status.expired {
                            println!(
                                "  re-login: hya auth login {} --oauth {}",
                                status.provider, oauth_type
                            );
                        }
                    }
                    None => {
                        println!("{}  kind={}", status.provider, status.kind);
                    }
                }
            }
            Ok(())
        }
    }
}
