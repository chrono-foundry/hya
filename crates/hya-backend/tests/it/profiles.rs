use std::time::Duration;

use crate::common::{Scratch, TestResult, assert_success, combined_text, run_bounded};

#[test]
fn profile_commands_use_selected_config_directory() -> TestResult {
    let scratch = Scratch::new("profiles")?;
    let custom = scratch.0.join("custom");
    let profiles = custom.join("profiles");
    std::fs::create_dir_all(&profiles)?;
    std::fs::write(profiles.join("default.toml"), "models_file = 'models.toml'")?;
    std::fs::write(
        profiles.join("review.toml"),
        "extends = 'default'\ndescription = 'Review changes'\nreasoning = 'high'",
    )?;
    let config = custom.join("custom.toml");
    let output = run_bounded(
        scratch
            .hya()
            .env("HYA_CONFIG", &config)
            .args(["profile", "list"]),
        Duration::from_secs(10),
    )?;
    assert_success("profiles", &output);
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "default\nreview\tReview changes\n"
    );
    let output = run_bounded(
        scratch
            .hya()
            .arg("--config")
            .arg(&config)
            .args(["profile", "show", "review"]),
        Duration::from_secs(10),
    )?;
    assert_success("profiles", &output);
    let shown = String::from_utf8(output.stdout)?;
    assert!(shown.contains("default -> review"), "{shown}");
    assert!(shown.contains("models.toml"), "{shown}");
    assert!(shown.contains("high"), "{shown}");
    let create = |name: &str| {
        run_bounded(
            scratch
                .hya()
                .arg("--config")
                .arg(&config)
                .args(["profile", "create", name]),
            Duration::from_secs(10),
        )
    };
    let output = create("auto")?;
    assert_success("profile create", &output);
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        profiles.join("auto.toml").to_string_lossy()
    );
    let output = run_bounded(
        scratch.hya().arg("--config").arg(&config).args([
            "--profile",
            "auto",
            "profile",
            "show",
            "auto",
        ]),
        Duration::from_secs(10),
    )?;
    assert_success("profile show created", &output);
    for bad in ["auto", "../x"] {
        let output = create(bad)?;
        assert!(!output.status.success(), "{bad} must be rejected");
    }
    Ok(())
}

#[test]
fn profile_flag_wins_over_environment_at_startup() -> TestResult {
    let scratch = Scratch::new("profile-startup")?;
    let config = scratch.0.join("config.toml");
    std::fs::write(&config, "schema_version = 3\nprofile = 'base-missing'")?;
    let profiles = scratch.0.join("profiles");
    std::fs::create_dir(&profiles)?;
    // Malformed known fields make the selected file visible at startup without
    // requiring a live provider or relying on a successful model call.
    std::fs::write(profiles.join("from-env.toml"), "description = 1")?;
    std::fs::write(profiles.join("from-cli.toml"), "description = 2")?;
    for (flag, selected) in [(None, "from-env"), (Some("from-cli"), "from-cli")] {
        let mut cmd = scratch.hya();
        cmd.arg("--config")
            .arg(&config)
            .env("HYA_PROFILE", "from-env")
            .arg("--bare");
        if let Some(flag) = flag {
            cmd.args(["--profile", flag]);
        }
        let output = run_bounded(cmd.args(["exec", "hello"]), Duration::from_secs(10))?;
        let text = combined_text(&output);
        assert!(
            !output.status.success() && text.contains(&format!("{selected}.toml")),
            "{text}"
        );
    }
    let output = run_bounded(
        scratch
            .hya()
            .arg("--config")
            .arg(&config)
            .args(["--bare", "exec", "hello"]),
        Duration::from_secs(10),
    )?;
    let text = combined_text(&output);
    assert!(
        !output.status.success() && text.contains("available profiles: from-cli, from-env"),
        "{text}"
    );
    Ok(())
}

#[test]
fn profile_show_redacts_secrets() -> TestResult {
    let scratch = Scratch::new("profile-redact")?;
    let config = scratch.0.join("config.toml");
    let profiles = scratch.0.join("profiles");
    std::fs::create_dir_all(&profiles)?;
    let sentinel = "super-secret-profile-token-xyz";
    std::fs::write(
        profiles.join("secret.toml"),
        format!(
            "[mcp.srv]\nurl = \"https://user:{sentinel}@mcp.example/sse\"\nheaders = {{ Authorization = \"Bearer {sentinel}\" }}\n\n[plugins.p.config]\napi_token = \"{sentinel}\"\n"
        ),
    )?;
    let output = run_bounded(
        scratch
            .hya()
            .arg("--config")
            .arg(&config)
            .args(["profile", "show", "secret"]),
        Duration::from_secs(10),
    )?;
    assert_success("profile show secret", &output);
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        !stdout.contains(sentinel),
        "profile show leaked secret: {stdout}"
    );
    assert!(stdout.contains("<redacted>"), "{stdout}");
    Ok(())
}
