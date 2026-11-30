use super::common::{Scratch, TestResult, combined_text};
use std::fs;
use std::process::Output;

#[test]
fn workflow_is_an_unknown_command_in_bare_or_when_bundle_disabled() -> TestResult {
    let s = Scratch::new("hya-wf-disabled")?;
    let unknown = |out: &Output| {
        out.status.code() == Some(2)
            && String::from_utf8_lossy(&out.stderr).contains("unrecognized subcommand 'workflow'")
    };
    let bare_out = s.hya().args(["--bare", "workflow", "list"]).output()?;
    assert!(unknown(&bare_out), "{}", combined_text(&bare_out));

    let cfg = s.0.join("config/hya");
    fs::create_dir_all(&cfg)?;
    fs::write(
        cfg.join("config.yaml"),
        "schema_version: 2\nbundles:\n  builtin:\n    profile: full\n    disable:\n      - hya/workflow\n",
    )?;
    let disabled_out = s.hya().args(["workflow", "list"]).output()?;
    assert!(unknown(&disabled_out), "{}", combined_text(&disabled_out));
    Ok(())
}
