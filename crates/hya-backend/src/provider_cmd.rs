//! `hya provider add|list|remove`: manage model provider declarations in
//! `models.toml` (`providers.<id>`), saving keys to `auth.json`, probing model
//! lists, and syncing a running backend without restart.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;

use crate::app::provider_control::{SavedProviderKey, persist_provider_upsert};
use crate::app::provider_kinds::ProviderKinds;
use crate::app::{auth, config, model_cache};
use anyhow::Context as _;
use clap::{Args, Subcommand};

use crate::prompt;

#[derive(Debug, Subcommand)]
pub(crate) enum ProviderCommand {
    /// Add (or replace) a provider: asks for anything not given as a flag,
    /// fetches the provider's model list with the key, then saves it.
    Add(AddArgs),
    /// List configured providers with their protocol, base URL, auth status, and model count.
    List {
        /// Fetch every provider's model list now instead of reading the cache.
        #[arg(long)]
        refresh: bool,
        /// Emit provider list as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a provider from models.toml along with its saved credentials and cached models.
    Remove {
        /// Provider id (as in `hya provider list`).
        id: String,
        /// Do not ask for confirmation.
        #[arg(short = 'y', long)]
        yes: bool,
    },
}

#[derive(Debug, Args)]
pub(crate) struct AddArgs {
    /// Provider id, the `<id>` of `<id>/<model>` (default: from the base URL host).
    #[arg(long)]
    name: Option<String>,
    /// API base URL, e.g. `https://api.openai.com/v1` (models are listed at `<base>/models`).
    #[arg(long, value_name = "URL")]
    base_url: Option<String>,
    /// Wire protocol the provider speaks: a registered `kind` label
    /// (`openai`, `anthropic`, `google`, `openai-response`, …).
    #[arg(long, value_name = "KIND")]
    protocol: Option<String>,
    /// API key (visible in process listings; prefer `--api-key-stdin` or interactive hidden prompt).
    #[arg(long, value_name = "KEY", conflicts_with = "api_key_stdin")]
    api_key: Option<String>,
    /// Read the API key from stdin without echoing.
    #[arg(long = "api-key-stdin", conflicts_with = "api_key")]
    api_key_stdin: bool,
    /// Replace an existing provider of the same id without asking.
    #[arg(short = 'y', long)]
    yes: bool,
}

/// Run one `hya provider` subcommand; `db` names the backend to keep in sync.
pub(crate) async fn run(
    command: ProviderCommand,
    db: String,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<()> {
    match command {
        ProviderCommand::Add(args) => add(args, &db, bare, bundles, pure).await,
        ProviderCommand::List { refresh, json } => {
            list(refresh, json, &db, bare, bundles, pure).await
        }
        ProviderCommand::Remove { id, yes } => remove(&id, yes, &db).await,
    }
}

fn required(question: &str, flag: &str, hidden: bool) -> anyhow::Result<String> {
    prompt::ask(question, hidden)?.with_context(|| format!("no answer on stdin; pass {flag}"))
}

fn suggested_id(base_url: &str) -> String {
    let host = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    if host.is_empty()
        || host == "localhost"
        || host.parse::<std::net::IpAddr>().is_ok()
        || host.starts_with('[')
    {
        return "local".to_string();
    }
    let labels: Vec<&str> = host
        .split('.')
        .filter(|label| !matches!(*label, "api" | "www" | "gateway"))
        .collect();
    let name = labels.first().copied().unwrap_or("provider");
    let id: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    if crate::provider::valid_provider_id(&id) && id != "hya" {
        id
    } else {
        "provider".to_string()
    }
}

fn check_id(id: &str) -> anyhow::Result<()> {
    if !crate::provider::valid_provider_id(id) || id == "hya" {
        anyhow::bail!("invalid provider id `{id}`: use letters, digits, `-`, or `_` (not `hya`)");
    }
    Ok(())
}

fn ask_base_url() -> anyhow::Result<String> {
    loop {
        let url = required(
            "Base URL (e.g. https://api.openai.com/v1): ",
            "--base-url",
            false,
        )?;
        match config::validate_base_url(&url) {
            Ok(()) => return Ok(url.trim_end_matches('/').to_string()),
            Err(error) => eprintln!("{error}"),
        }
    }
}

fn kind_menu(kinds: &ProviderKinds) -> Vec<(&str, &str)> {
    kinds
        .labels()
        .filter_map(|label| {
            let protocol = kinds.protocol(label)?;
            (protocol.kind() == label).then(|| (label, protocol.description()))
        })
        .collect()
}

fn ask_protocol(base_url: &str, kinds: &ProviderKinds) -> anyhow::Result<String> {
    let menu = kind_menu(kinds);
    let guess = menu
        .iter()
        .position(|(label, _)| base_url.contains(label))
        .or_else(|| menu.iter().position(|(label, _)| *label == "openai"))
        .unwrap_or(0);
    let width = menu.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
    eprintln!("Protocol:");
    for (index, (label, description)) in menu.iter().enumerate() {
        eprintln!("  {}) {label:<width$}  {description}", index + 1);
    }
    loop {
        let answer = required(&format!("Choose [{}]: ", guess + 1), "--protocol", false)?;
        let chosen = if answer.is_empty() {
            menu.get(guess)
        } else {
            answer
                .parse::<usize>()
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| menu.get(index))
                .or_else(|| menu.iter().find(|(label, _)| *label == answer))
        };
        match chosen {
            Some((label, _)) => return Ok((*label).to_string()),
            None => eprintln!("choose 1-{} or a kind label", menu.len()),
        }
    }
}

fn ask_id(base_url: &str) -> anyhow::Result<String> {
    let suggested = suggested_id(base_url);
    loop {
        let answer = required(&format!("Provider name [{suggested}]: "), "--name", false)?;
        let id = if answer.is_empty() {
            suggested.clone()
        } else {
            answer
        };
        match check_id(&id) {
            Ok(()) => return Ok(id),
            Err(error) => eprintln!("{error}"),
        }
    }
}

const SHOWN_MODELS: usize = 20;

fn model_summary(ids: &[&str]) -> String {
    let mut out = String::new();
    let mut width = 0;
    for id in ids.iter().take(SHOWN_MODELS) {
        if width > 0 && width + id.len() + 2 > 78 {
            out.push('\n');
            width = 0;
        }
        if width == 0 {
            out.push_str("  ");
            width = 2;
        } else {
            out.push_str(", ");
            width += 2;
        }
        out.push_str(id);
        width += id.len();
    }
    if ids.len() > SHOWN_MODELS {
        out.push_str(&format!(
            "\n  … and {} more (`hya model list`)",
            ids.len() - SHOWN_MODELS
        ));
    }
    out
}

fn confirm_replace(id: &str, yes: bool) -> anyhow::Result<()> {
    let Some(existing) = config::provider_declarations()?
        .into_iter()
        .find(|provider| provider.id == id)
    else {
        return Ok(());
    };
    if yes
        || prompt::confirm(&format!(
            "Provider `{id}` exists ({}, {}). Replace it?",
            existing.kind, existing.base_url
        ))?
    {
        return Ok(());
    }
    anyhow::bail!("provider `{id}` left unchanged")
}

async fn add(
    args: AddArgs,
    db: &str,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<()> {
    let named = match &args.name {
        Some(name) => {
            check_id(name)?;
            confirm_replace(name, args.yes)?;
            Some(name.clone())
        }
        None => None,
    };
    let kinds = crate::app::provider_kinds::load_for_selection(bare, bundles, pure).await?;
    // A given `--protocol` is checked before any prompt and saved as its
    // canonical kind label, so an alias never reaches `models.toml`.
    let given = match &args.protocol {
        Some(label) => Some(
            kinds
                .protocol(label)
                .map(|protocol| protocol.kind().to_string())
                .ok_or_else(|| {
                    anyhow::anyhow!("--protocol: {}", config::unknown_kind(label, &kinds))
                })?,
        ),
        None => None,
    };
    let base_url = match args.base_url {
        Some(url) => {
            config::validate_base_url(&url).map_err(anyhow::Error::msg)?;
            url.trim_end_matches('/').to_string()
        }
        None => ask_base_url()?,
    };
    let protocol = match given {
        Some(protocol) => protocol,
        None => ask_protocol(&base_url, &kinds)?,
    };
    let api_key = if args.api_key_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("read API key from stdin")?;
        buf
    } else if let Some(key) = args.api_key {
        key
    } else {
        required(
            "API key (input hidden; empty for none): ",
            "--api-key-stdin",
            true,
        )?
    };
    let api_key = Some(api_key.trim().to_string()).filter(|key| !key.is_empty());

    let probe_id = named.clone().unwrap_or_else(|| suggested_id(&base_url));
    eprintln!("Fetching models from {base_url}/models …");
    let discovery =
        config::probe_provider(&probe_id, &protocol, &base_url, api_key.as_deref(), &kinds)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    let ids = discovery.model_ids();
    if discovery.ok() {
        println!(
            "Found {} model{}:",
            ids.len(),
            if ids.len() == 1 { "" } else { "s" }
        );
        if !ids.is_empty() {
            println!("{}", model_summary(&ids));
        }
    } else {
        let reason = match discovery.label() {
            "auth_rejected" => "the endpoint rejected the API key".to_string(),
            "auth_required" => "the endpoint requires an API key".to_string(),
            label => label.replace('_', " "),
        };
        let detail = discovery
            .error_message()
            .map(|message| format!(" ({message})"))
            .unwrap_or_default();
        eprintln!("Could not list models: {reason}{detail}.");
        if !prompt::confirm("Save the provider anyway?")? {
            anyhow::bail!("provider not saved: {reason}");
        }
    }

    let id = match named {
        Some(id) => id,
        None => {
            let id = ask_id(&base_url)?;
            confirm_replace(&id, args.yes)?;
            id
        }
    };

    let config_path = config::active_config_path();
    persist_provider_upsert(
        &config_path,
        &id,
        &protocol,
        &base_url,
        api_key
            .as_deref()
            .map_or(SavedProviderKey::Remove, SavedProviderKey::Set),
        Some(&discovery),
        &kinds,
    )
    .await?;

    println!(
        "Saved provider `{id}` ({protocol}, {base_url}) to {}",
        config::active_models_path()?.display()
    );
    if api_key.is_some()
        && let Some(path) = auth::auth_file_path()
    {
        println!("Saved its key to {}", path.display());
    }
    if let Some(first) = ids.first() {
        println!(
            "Use a model with `hya -m {id}/{first}`, or set it default via `hya model default {id}/{first}`"
        );
    }
    sync_running_backend(db, &id, SyncAction::Rebuild).await;
    Ok(())
}

async fn list(
    refresh: bool,
    json: bool,
    db: &str,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
) -> anyhow::Result<()> {
    let declared = config::provider_declarations()?;
    let orphans: Vec<String> = auth::list_tokens()
        .context("list saved keys")?
        .into_iter()
        .filter(|id| !declared.iter().any(|provider| &provider.id == id))
        .collect();
    if !json && declared.is_empty() && orphans.is_empty() {
        println!("No providers configured. Add one with `hya provider add`.");
        return Ok(());
    }
    let mut model_counts: BTreeMap<String, usize> = BTreeMap::new();
    if !declared.is_empty() {
        let refreshed = refresh
            && !bare
            && bundles.is_none()
            && !pure
            && refresh_through_backend(db, None).await?.is_some();
        let parsed = config::parse()?.context("models.toml is missing")?;
        let kinds = crate::app::provider_kinds::load_for_selection(bare, bundles, pure).await?;
        let resolved = config::resolve(parsed, &kinds).await?;
        let catalog = if refresh && !refreshed {
            config::rebuild_providers(
                None,
                config::DiscoverMode::Always,
                resolved.catalog.as_ref(),
                &resolved.router,
                &kinds,
            )
            .await?
            .catalog
        } else {
            resolved.catalog
        };
        for model in catalog.models() {
            *model_counts.entry(model.provider_id.clone()).or_default() += 1;
        }
    }
    if json {
        let mut rows = Vec::with_capacity(declared.len());
        for provider in &declared {
            let auth_source = match auth::load_credential(&provider.id)? {
                Some(credential) if !credential.signed_in() => "signed_out",
                Some(credential) if credential.oauth().is_some() => "oauth",
                Some(_) => "saved_key",
                None if provider.inline_api_key => "config_api_key",
                None => "none",
            };
            rows.push(serde_json::json!({
                "id": provider.id,
                "protocol": provider.kind,
                "base_url": provider.base_url,
                "auth": auth_source,
                "models": model_counts.get(&provider.id).copied().unwrap_or(0),
            }));
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "providers": rows,
                "orphan_credentials": orphans,
            }))?
        );
        return Ok(());
    }
    for provider in &declared {
        let key = match auth::load_credential(&provider.id)? {
            Some(credential) if !credential.signed_in() => "signed out",
            Some(credential) if credential.oauth().is_some() => "oauth",
            Some(_) => "saved key",
            None if provider.inline_api_key => "config api_key",
            None => "no key",
        };
        let count = model_counts.get(&provider.id).copied().unwrap_or(0);
        println!(
            "{}  {}  {}  {key}  ({count} model{})",
            provider.id,
            provider.kind,
            provider.base_url,
            if count == 1 { "" } else { "s" }
        );
    }
    if !declared.is_empty() {
        println!("Run `hya model list [<provider>]` to inspect individual models.");
    }
    if !orphans.is_empty() {
        if !declared.is_empty() {
            println!();
        }
        println!(
            "Saved credentials without a provider in models.toml (`hya auth logout <id> --forget` deletes one):"
        );
        for id in orphans {
            println!("  {id}");
        }
    }
    Ok(())
}

async fn remove(id: &str, yes: bool, db: &str) -> anyhow::Result<()> {
    let Some(provider) = config::provider_declarations()?
        .into_iter()
        .find(|provider| provider.id == id)
    else {
        anyhow::bail!("provider `{id}` is not configured (see `hya provider list`)");
    };
    if !yes
        && !prompt::confirm(&format!(
            "Remove provider `{id}` ({}, {}) with its saved key and cached models?",
            provider.kind, provider.base_url
        ))?
    {
        anyhow::bail!("provider `{id}` left unchanged");
    }
    config::remove_provider_entry(&config::active_config_path(), id)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    auth::remove_token(id).with_context(|| format!("remove the key of `{id}`"))?;
    model_cache::store_provider_or_warn(id, &[]).await;
    println!("Removed provider `{id}`");
    for path in config::provider_model_references(id)? {
        println!("warning: `{path}` in config.toml still names a model of `{id}`");
    }
    sync_running_backend(db, id, SyncAction::Drop).await;
    Ok(())
}

pub(crate) enum SyncAction {
    /// Re-read the provider from config, credential, and cache (fetching its models).
    Rebuild,
    /// Drop the removed provider's route and models.
    Drop,
}

/// Bring the database's running backend (if any) up to date without a restart.
pub(crate) async fn sync_running_backend(db: &str, id: &str, action: SyncAction) {
    let Some(found) = crate::daemon::running(db).await else {
        return;
    };
    let url = found.url.trim_end_matches('/');
    let client = reqwest::Client::new();
    let request = match action {
        SyncAction::Rebuild => client
            .post(format!("{url}/v2/providers/{id}/refresh"))
            .json(&serde_json::json!({})),
        // Deleting the (already deleted) credentials drops the route and
        // models of a provider no longer in models.toml.
        SyncAction::Drop => client.delete(format!("{url}/v2/auth/{id}")),
    };
    match request
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
    {
        Ok(response) if response.status().is_success() => {
            println!("Updated the running backend at {url}");
        }
        Ok(response) => eprintln!(
            "warning: the running backend at {url} answered {} for `{id}`; `hya server restart` applies the change",
            response.status()
        ),
        Err(error) => eprintln!(
            "warning: could not reach the running backend at {url} ({error}); `hya server restart` applies the change"
        ),
    }
}

/// Refresh the model list of every declared provider (only `only` when given)
/// through the database's running backend.
pub(crate) async fn refresh_through_backend(
    db: &str,
    only: Option<&str>,
) -> anyhow::Result<Option<BTreeSet<String>>> {
    let Some(found) = crate::daemon::running(db).await else {
        return Ok(None);
    };
    let url = found.url.trim_end_matches('/');
    let client = reqwest::Client::new();
    let mut refreshed = BTreeSet::new();
    for provider in config::provider_declarations()? {
        let id = provider.id.as_str();
        if only.is_some_and(|only| only != id) {
            continue;
        }
        let response = client
            .post(format!("{url}/v2/providers/{id}/refresh"))
            .json(&serde_json::json!({}))
            .timeout(std::time::Duration::from_secs(120))
            .send()
            .await
            .with_context(|| format!("ask the backend at {url} to refresh `{id}`"))?;
        let status = response.status();
        let body: serde_json::Value = response
            .json()
            .await
            .with_context(|| format!("read the backend's refresh answer for `{id}`"))?;
        if !status.is_success() {
            anyhow::bail!("the backend at {url} answered {status} refreshing `{id}`: {body}");
        }
        let discovery = &body["discovery"];
        if let Some(error) = discovery["errorMessage"]
            .as_str()
            .filter(|error| !error.is_empty())
        {
            eprintln!(
                "hya: {id}: model list {}: {error}",
                discovery["result"].as_str().unwrap_or("failed")
            );
        }
        refreshed.insert(provider.id);
    }
    Ok((!refreshed.is_empty()).then_some(refreshed))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn suggested_id_and_check_id() {
        for (url, expected) in [
            ("https://api.openai.com/v1", "openai"),
            ("https://gateway.example.org/v1", "example"),
            ("http://127.0.0.1:8080/v1", "local"),
            ("http://localhost:11434/v1", "local"),
            ("http://[::1]:8000/v1", "local"),
            ("https://api.hya.dev/v1", "provider"),
        ] {
            assert_eq!(suggested_id(url), expected, "{url}");
        }
        assert!(check_id("acme-1_2").is_ok());
        for bad in ["", "hya", "acme.3", "bad/id", "has space"] {
            assert!(check_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn model_summary_wraps_and_truncates_beyond_shown_limit() {
        let short = model_summary(&["alpha", "beta"]);
        assert_eq!(short, "  alpha, beta");

        let long_names: Vec<String> = (0..25).map(|i| format!("model-name-long-{i:02}")).collect();
        let refs: Vec<&str> = long_names.iter().map(String::as_str).collect();
        let summary = model_summary(&refs);
        assert!(summary.contains("model-name-long-00"), "{summary}");
        assert!(summary.contains("model-name-long-19"), "{summary}");
        assert!(!summary.contains("model-name-long-20"), "{summary}");
        assert!(summary.contains("… and 5 more"), "{summary}");
        assert!(summary.lines().count() > 3, "expected wrapping:\n{summary}");
    }
}
