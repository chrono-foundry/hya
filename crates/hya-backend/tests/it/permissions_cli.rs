use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn run(home: &Path, args: &[&str]) -> anyhow::Result<Output> {
    Ok(Command::new(env!("CARGO_BIN_EXE_hya"))
        .current_dir(home)
        .env_clear()
        .env("HYA_HOME", home)
        .env("HYA_DISABLE_LOCAL_DISCOVERY", "1")
        .env("HYA_DISABLE_MODELS_FETCH", "1")
        .args(args)
        .output()?)
}

fn success(home: &Path, args: &[&str]) -> anyhow::Result<Output> {
    let output = run(home, args)?;
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output)
}

fn json(home: &Path, args: &[&str]) -> anyhow::Result<Value> {
    Ok(serde_json::from_slice(&success(home, args)?.stdout)?)
}

#[test]
fn trust_and_rule_edits_preserve_comments() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    std::fs::create_dir(home.join("config"))?;
    let file = home.join("config/permissions.toml");
    std::fs::write(&file, "# my comment\nschema_version = 1\n")?;

    success(home, &["trust", "set", "all", "."])?;
    assert_eq!(json(home, &["trust", "list", "--json"])?[0]["trust"], "all");
    success(home, &["trust", "limited"])?;
    assert!(String::from_utf8(success(home, &["trust", "show"])?.stdout)?.contains("limited"));
    success(home, &["trust", ".", "none"])?;
    assert_eq!(
        json(home, &["trust", "list", "--json"])?[0]["trust"],
        "none"
    );

    success(home, &["permissions", "add", "allow", "Bash(git status)"])?;
    success(
        home,
        &["permissions", "add", "deny", "Read(.env)", "--project", "."],
    )?;
    let shown = json(home, &["permissions", "show", "--dir", ".", "--json"])?;
    assert_eq!(shown["allow"][0], "Bash(git status)");
    assert_eq!(shown["deny"][0], "Read(.env)");
    assert_eq!(shown["trust"], "none");
    let rows = json(home, &["permissions", "list", "--json"])?;
    let id = rows[0]["id"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("missing rule ID"))?;
    success(home, &["permissions", "revoke", id])?;
    success(
        home,
        &["permissions", "revoke", "Read(.env)", "--project", "."],
    )?;
    assert_eq!(
        json(home, &["permissions", "list", "--json"])?,
        serde_json::json!([])
    );
    assert!(std::fs::read_to_string(file)?.starts_with("# my comment"));
    Ok(())
}

#[test]
fn headless_exec_obeys_trust_and_never_saves_the_override() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    std::fs::create_dir(home.join(".hya"))?;
    std::fs::write(home.join(".hya/config.toml"), "invalid = [")?;
    let exec = ["--bare", "--model", "hya/offline", "exec", "hello"];
    let limited = success(home, &exec)?;
    let stderr = String::from_utf8(limited.stderr)?;
    assert_eq!(
        stderr.matches("opening in limited mode").count(),
        1,
        "{stderr}"
    );

    let forced = run(home, &[&["--trust", "all"][..], &exec].concat())?;
    assert!(!forced.status.success());
    assert!(String::from_utf8(forced.stderr)?.contains(".hya/config.toml"));
    assert_eq!(
        json(home, &["trust", "list", "--json"])?,
        serde_json::json!([])
    );

    success(home, &["trust", "all"])?;
    let trusted = run(home, &exec)?;
    assert!(!trusted.status.success());
    assert!(String::from_utf8(trusted.stderr)?.contains(".hya/config.toml"));

    success(home, &["trust", "none"])?;
    let blocked = run(home, &[&["--trust", "all"][..], &exec].concat())?;
    assert!(!blocked.status.success());
    let stderr = String::from_utf8(blocked.stderr)?;
    assert!(
        stderr.contains("permissions.toml") && stderr.contains("hya trust"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn config_resolves_and_validates_the_profile_permissions_file() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let home = home.path();
    std::fs::create_dir_all(home.join("config/profiles"))?;
    std::fs::write(home.join("config/config.toml"), "schema_version = 3")?;
    std::fs::write(
        home.join("config/profiles/review.toml"),
        "permissions_file = 'rules.toml'",
    )?;
    let file = home.join("config/profiles/rules.toml");
    assert_eq!(
        json(home, &["config", "paths", "--profile", "review", "--json"])?["permissions_file"],
        file.to_string_lossy().as_ref()
    );
    std::fs::write(
        &file,
        "schema_version = 1\n[presets.review]\nallow = ['Read(']",
    )?;
    let output = run(home, &["config", "validate", "--profile", "review"])?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        stderr.contains("rules.toml") && stderr.contains("Read("),
        "{stderr}"
    );
    Ok(())
}
