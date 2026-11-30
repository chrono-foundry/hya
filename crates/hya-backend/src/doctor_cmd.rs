//! `hya doctor`: read-only local environment health check (config, auth,
//! daemon, bundles, Bun/TUI assets).

use serde::Serialize;

use crate::{auth, config, daemon, frontend};

#[derive(Debug, Serialize)]
struct DoctorCheck {
    name: &'static str,
    ok: bool,
    detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    version: &'static str,
    healthy: bool,
    checks: Vec<DoctorCheck>,
}

/// Run `hya doctor`. Returns process exit code (`0` healthy, `1` issues found).
pub(crate) async fn run(
    db: &str,
    bare: bool,
    bundles: Option<&str>,
    pure: bool,
    json: bool,
) -> anyhow::Result<i32> {
    let mut checks = Vec::new();

    // 1. Config file
    let config_path = config::active_config_path();
    let config_check = match config::parse() {
        Ok(Some(parsed)) => DoctorCheck {
            name: "config",
            ok: true,
            detail: format!(
                "{} ({} provider(s), default_model={})",
                config_path.display(),
                parsed.provider_count(),
                parsed.default_model().unwrap_or("(unset)")
            ),
            hint: None,
        },
        Ok(None) => DoctorCheck {
            name: "config",
            ok: true,
            detail: format!(
                "{} (not created yet; defaults active)",
                config_path.display()
            ),
            hint: Some("run `hya provider add` to configure a model provider".into()),
        },
        Err(error) => DoctorCheck {
            name: "config",
            ok: false,
            detail: format!("{}: {error}", config_path.display()),
            hint: Some("fix TOML syntax or schema errors in config.toml (or run `hya-migration run` for legacy config.yaml)".into()),
        },
    };
    checks.push(config_check);

    // 2. Auth credentials
    let auth_check = match auth::auth_dir() {
        Some(dir) => match hya_app::oauth::oauth_status_in(&dir, None) {
            Ok(statuses) => {
                let expired: Vec<String> = statuses
                    .iter()
                    .filter(|s| s.expired)
                    .map(|s| s.provider.clone())
                    .collect();
                if expired.is_empty() {
                    DoctorCheck {
                        name: "auth",
                        ok: true,
                        detail: format!(
                            "{} saved credential(s) in {}",
                            statuses.len(),
                            dir.display()
                        ),
                        hint: None,
                    }
                } else {
                    DoctorCheck {
                        name: "auth",
                        ok: false,
                        detail: format!("expired OAuth credential(s): {}", expired.join(", ")),
                        hint: Some(
                            "re-authenticate with `hya auth login <provider> --oauth <type>`"
                                .into(),
                        ),
                    }
                }
            }
            Err(error) => DoctorCheck {
                name: "auth",
                ok: false,
                detail: format!("failed to inspect {}: {error}", dir.display()),
                hint: None,
            },
        },
        None => DoctorCheck {
            name: "auth",
            ok: false,
            detail: "no data directory (HYA_HOME / XDG_DATA_HOME / HOME unset)".into(),
            hint: None,
        },
    };
    checks.push(auth_check);

    // 3. Bundles selection & CLI contributions
    let bundle_check = match hya_app::builtin_selection_for(bare, bundles) {
        Ok(selection) => {
            let enabled_count = hya_bundle::FIRST_PARTY_BUNDLES
                .iter()
                .filter(|id| selection.is_enabled(id))
                .count();
            match hya_app::cli_contributions_for(bare, bundles, pure).await {
                Ok(contribs) => DoctorCheck {
                    name: "bundles",
                    ok: true,
                    detail: format!(
                        "{enabled_count}/{} built-in bundle(s) enabled, {} CLI contribution(s)",
                        hya_bundle::FIRST_PARTY_BUNDLES.len(),
                        contribs.len()
                    ),
                    hint: None,
                },
                Err(error) => DoctorCheck {
                    name: "bundles",
                    ok: false,
                    detail: format!("bundle CLI resolution failed: {error}"),
                    hint: Some("run `hya bundle list` to inspect installed bundles".into()),
                },
            }
        }
        Err(error) => DoctorCheck {
            name: "bundles",
            ok: false,
            detail: format!("invalid bundle selection: {error}"),
            hint: None,
        },
    };
    checks.push(bundle_check);

    // 4. Backend daemon for `--db`
    let daemon_check = match daemon::running(db).await {
        Some(found) => DoctorCheck {
            name: "daemon",
            ok: true,
            detail: format!(
                "running pid {} at {} (v{}, db {})",
                found.pid, found.url, found.version, db
            ),
            hint: None,
        },
        None => DoctorCheck {
            name: "daemon",
            ok: true,
            detail: format!("stopped for {db}"),
            hint: Some("start with `hya server start` or launch bare `hya`".into()),
        },
    };
    checks.push(daemon_check);

    // 5. Bun / TUI / WebUI availability (informational if headless-only)
    let bun_check = match frontend::check_bun(hya_app::plugins::find_bun()) {
        Ok(path) => DoctorCheck {
            name: "frontend",
            ok: true,
            detail: format!("Bun available at {}", path.display()),
            hint: None,
        },
        Err(reason) => DoctorCheck {
            name: "frontend",
            ok: true,
            detail: format!("Bun unavailable ({reason})"),
            hint: Some(
                "interactive `hya` needs Bun; headless `hya exec` and `hya server` work without it"
                    .into(),
            ),
        },
    };
    checks.push(bun_check);

    let healthy = checks.iter().all(|c| c.ok);
    let report = DoctorReport {
        version: hya_version::VERSION,
        healthy,
        checks,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("hya doctor (v{})", report.version);
        for check in &report.checks {
            let badge = if check.ok { "ok  " } else { "FAIL" };
            println!("  [{badge}] {:<10} {}", check.name, check.detail);
            if let Some(hint) = &check.hint {
                println!("         hint: {hint}");
            }
        }
    }
    Ok(if healthy { 0 } else { 1 })
}
