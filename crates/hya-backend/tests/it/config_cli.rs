use std::path::Path;
use std::process::{Command, Output};

use anyhow::Context as _;
use serde_json::Value;

fn run(home: &Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(crate::common::hya_bin())
        .current_dir(home)
        .env_clear()
        .env("HYA_HOME", home)
        .args(args)
        .output()
}

fn write(home: &Path, path: &str, text: &str) -> anyhow::Result<()> {
    let path = home.join(path);
    std::fs::create_dir_all(path.parent().context("fixture parent directory")?)?;
    std::fs::write(path, text)?;
    Ok(())
}

fn json(output: Output) -> anyhow::Result<Value> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// Diagnostics still report a broken config.toml or an unknown profile, which now also
/// decide the state directory.
#[test]
fn validate_and_doctor_report_a_broken_config_or_unknown_profile() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    for (setup, unknown) in [("profile = [", false), ("profile = \"nope\"", true)] {
        write(home.path(), "config/config.toml", setup)?;
        let validate = run(home.path(), &["config", "validate", "--json"])?;
        assert!(!validate.status.success());
        let report: Value = serde_json::from_slice(&validate.stdout)?;
        assert_eq!(report["ok"], false, "{report}");
        let doctor = run(home.path(), &["doctor", "--json"])?;
        let report: Value = serde_json::from_slice(&doctor.stdout)
            .with_context(|| String::from_utf8_lossy(&doctor.stderr).into_owned())?;
        let text = report.to_string();
        assert!(
            text.contains(if unknown {
                "hya profile create"
            } else {
                "config.toml"
            }),
            "{text}"
        );
    }
    Ok(())
}

#[test]
fn doctor_names_the_configuration_file_that_is_broken() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let hint = || -> anyhow::Result<String> {
        let doctor = run(home.path(), &["doctor", "--json"])?;
        let report: Value = serde_json::from_slice(&doctor.stdout)?;
        Ok(report.to_string())
    };
    write(home.path(), "config/config.toml", "schema_version = 3\n")?;
    write(home.path(), "config/models.toml", "[providers.ollama]\n")?;
    let text = hint()?;
    assert!(text.contains("schema errors in models.toml"), "{text}");
    assert!(text.contains("requires schema_version = 1"), "{text}");
    write(home.path(), "config/config.toml", "default_model = [")?;
    let text = hint()?;
    assert!(text.contains("schema errors in config.toml"), "{text}");
    Ok(())
}

#[test]
fn schema_outputs_all_published_ids_and_writes_files() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    assert_eq!(
        json(run(home.path(), &["config", "schema"])?)?["$id"],
        "https://hya.ed-aisys.com/schema/v3/config.json"
    );
    for kind in ["models", "profile", "tui", "permissions"] {
        let output = run(
            home.path(),
            &["config", "schema", kind, "-o", "schema.json"],
        )?;
        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        let schema: Value =
            serde_json::from_slice(&std::fs::read(home.path().join("schema.json"))?)?;
        assert_eq!(
            schema["$id"],
            format!("https://hya.ed-aisys.com/schema/v3/{kind}.json")
        );
    }
    Ok(())
}

#[test]
fn show_merges_profile_and_redacts_secrets_in_both_modes() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    write(
        home.path(),
        "config/config.toml",
        r#"
schema_version = 3
[mcp.example]
env = { LOGIN = "raw-env-666", OTHER = "{env:KEEP_ME}" }
url = "https://user:raw-url-666@example.test"
[plugins.analyzer.config]
authorization = "raw-header-666"
arbitrary = "raw-plugin-666"
[bundles."hya/network".websearch]
api_key = "raw-key-666"
"#,
    )?;
    write(
        home.path(),
        "config/profiles/default.toml",
        "default_model = 'hya/offline'",
    )?;
    write(
        home.path(),
        "config/profiles/review.toml",
        "extends = 'default'\nreasoning = 'high'",
    )?;
    for flags in [&["--effective"][..], &["--json"][..], &[][..]] {
        let output = run(
            home.path(),
            &[&["config", "show", "--profile", "review"], flags].concat(),
        )?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout)?;
        assert!(!stdout.contains("raw-"), "{stdout}");
        assert!(stdout.contains("<redacted>"));
        assert!(stdout.contains("{env:KEEP_ME}"));
        assert!(stdout.contains("hya/offline"));
        if !flags.is_empty() {
            assert!(stdout.contains("profiles/review.toml"));
        }
        if flags == ["--json"] {
            let report: Value = serde_json::from_str(&stdout)?;
            assert_eq!(report["effective"]["reasoning"], "high");
            assert!(
                report["provenance"]
                    .as_array()
                    .context("provenance entries")?
                    .iter()
                    .any(|entry| entry["sources"][0] == "cli:--profile")
            );
        }
    }
    Ok(())
}

#[test]
fn paths_and_validate_resolve_inherited_models_and_tui() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    write(home.path(), "config/config.toml", "schema_version = 3")?;
    write(
        home.path(),
        "config/profiles/default.toml",
        "models_file = 'models/review.toml'",
    )?;
    write(
        home.path(),
        "config/profiles/review.toml",
        "extends = 'default'",
    )?;
    write(
        home.path(),
        "config/profiles/models/review.toml",
        "schema_version = 1\n[providers.openai]",
    )?;
    let paths = json(run(
        home.path(),
        &["--profile", "review", "config", "paths", "--json"],
    )?)?;
    assert_eq!(
        paths["models_file"],
        home.path()
            .join("config/profiles/models/review.toml")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(paths["active_profile"], "review");
    assert_eq!(
        paths["auth_file"],
        home.path()
            .join("data/auth.json")
            .to_str()
            .context("UTF-8 path")?
    );
    let review_state = home.path().join("state/profiles/review");
    assert_eq!(
        paths["db_file"],
        review_state
            .join("sessions.db")
            .to_str()
            .context("UTF-8 path")?
    );
    assert_eq!(
        paths["tui_state_file"],
        review_state
            .join("tui-state.json")
            .to_str()
            .context("UTF-8 path")?
    );
    let base = json(run(home.path(), &["config", "paths", "--json"])?)?;
    assert_eq!(
        base["db_file"],
        home.path()
            .join("state/sessions.db")
            .to_str()
            .context("UTF-8 path")?
    );
    let missing = run(home.path(), &["--profile", "nope", "config", "paths"])?;
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("hya profile create nope"));
    assert!(!home.path().join("state/profiles/nope").exists());
    let args = ["config", "validate", "--profile", "review", "--json"];
    assert_eq!(json(run(home.path(), &args)?)?["ok"], true);
    for (path, contents, diagnostic) in [
        ("config/tui.toml", "version = 1", "version = 2"),
        ("config/tui.toml", "version = [", "line 1"),
        (
            "config/profiles/models/review.toml",
            "schema_version = 2",
            "schema_version = 1",
        ),
    ] {
        write(home.path(), path, contents)?;
        let output = run(home.path(), &args)?;
        assert!(!output.status.success());
        let error: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(error["ok"], false);
        assert!(
            error["error"]
                .as_str()
                .context("error diagnostic")?
                .contains(path),
            "{error}"
        );
        assert!(
            error["error"]
                .as_str()
                .context("error diagnostic")?
                .contains(diagnostic),
            "{error}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn validates_only_trusted_registered_project_layers() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    write(
        home.path(),
        "project/.hya/config.local.toml",
        "models_file = 'forbidden.toml'",
    )?;
    let project = home.path().join("project");
    let args = [
        "config",
        "validate",
        "--dir",
        project.to_str().context("UTF-8 path")?,
        "--json",
    ];
    assert_eq!(json(run(home.path(), &args)?)?["ok"], true);
    std::fs::create_dir_all(home.path().join("state"))?;
    let database = home.path().join("state/sessions.db");
    let store =
        hya_backend::store::SessionStore::connect(database.to_str().context("UTF-8 path")?).await?;
    store
        .create_project("Example", &[project.to_string_lossy().into_owned()])
        .await?;
    assert_eq!(json(run(home.path(), &args)?)?["ok"], true);
    for trust in ["none", "limited"] {
        write(
            home.path(),
            "config/permissions.toml",
            &format!(
                "schema_version = 1\n[projects.{}]\ntrust = '{trust}'",
                serde_json::to_string(&project)?
            ),
        )?;
        assert_eq!(json(run(home.path(), &args)?)?["ok"], true);
    }
    write(
        home.path(),
        "config/permissions.toml",
        &format!(
            "schema_version = 1\n[projects.{}]\ntrust = 'all'",
            serde_json::to_string(&project)?
        ),
    )?;
    for local in [
        "models_file = 'forbidden.toml'",
        "[tools.builtin]\ndisable = ['bash']",
    ] {
        write(home.path(), "project/.hya/config.local.toml", local)?;
        let output = run(home.path(), &args)?;
        assert!(!output.status.success());
        let error: Value = serde_json::from_slice(&output.stdout)?;
        assert!(
            error["error"]
                .as_str()
                .context("error diagnostic")?
                .contains("forbidden project key"),
            "{error}"
        );
    }
    Ok(())
}

/// The keys of `tools.builtin` may come from different layers.
#[test]
fn builtin_switches_are_checked_after_the_layers_are_merged() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let danger = "dangerously_disable_read_and_leave_model_without_any_tools = true";
    write(
        home.path(),
        "config/profiles/bare-model.toml",
        &format!("[tools.builtin]\n{danger}\n"),
    )?;
    for (all, valid) in [(true, true), (false, false)] {
        write(
            home.path(),
            "config/config.toml",
            &format!(
                "schema_version = 3\nprofile = 'bare-model'\n[tools.builtin]\ndisable_all = {all}\n"
            ),
        )?;
        let output = run(home.path(), &["config", "validate", "--json"])?;
        assert_eq!(
            output.status.success(),
            valid,
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    Ok(())
}
