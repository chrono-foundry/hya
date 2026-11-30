//! Real-binary integration tests for `hya workflow` (contributed by
//! `hya/workflow`): offline fan-in run, cross-process durable Session handoff,
//! and the shipped Argus WorkflowBundle. Input/revision parsing, output
//! formatting, and catalog scope resolution are unit tests of the bundle's
//! `cli.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use hya_bundle::BundleSource;
use hya_bundle_tooling::write_public_package;
use serde_json::Value;

use crate::common::{
    Scratch, TestResult, assert_no_memory_fallback, assert_success, combined_text, create_db,
};

const FAN_JOIN_WF: &str = "---\nkind: Workflow\nname: fan-join\ndescription: Two parallel branches joined.\ninputs:\n  topic: Subject.\nnodes:\n  branch-a: { agent: hya-scout, directive: 'alpha {{input.topic}}' }\n  branch-b: { agent: hya-task, directive: 'beta {{input.topic}}' }\n  merge: { agent: hya-task, directive: MERGED REPORT }\n---\nflowchart TD\n  branch-a & branch-b --> merge\n";
const ECHO_WF: &str = "---\nkind: Workflow\nname: echo-input\ndescription: Echo.\ninputs:\n  v: Any value.\nnodes:\n  capture: { agent: hya-task, directive: 'captured={{input.v}}' }\n---\nflowchart TD\n  capture\n";
const ROUTED_WF: &str = "---\nkind: Workflow\nname: routed\ndescription: Routed.\nnodes:\n  execute: { agent: hya-task, directive: Execute, model: { id: hya/offline } }\n---\nflowchart TD\n  execute\n";

fn write_wf(s: &Scratch, file: &str, body: &str) -> Result<(), std::io::Error> {
    let config = s.0.join("config/hya");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("permissions.toml"),
        format!(
            "schema_version = 1\n[projects.{}]\ntrust = \"all\"\n",
            serde_json::Value::String(s.0.to_string_lossy().into_owned())
        ),
    )?;
    let dir = s.0.join(".hya/workflows");
    fs::create_dir_all(&dir)?;
    fs::write(dir.join(file), body)
}

fn wf(s: &Scratch, db: Option<&Path>, args: &[&str]) -> Result<Output, std::io::Error> {
    let mut cmd = s.hya();
    cmd.env(
        "HYA_PERMISSIONS_CONFIG",
        s.0.join("config/hya/permissions.toml"),
    );
    if let Some(db) = db {
        cmd.arg("--db").arg(db);
    }
    cmd.arg("workflow").args(args).output()
}

fn wf_json(
    label: &str,
    s: &Scratch,
    db: Option<&Path>,
    args: &[&str],
) -> Result<Value, Box<dyn std::error::Error>> {
    let out = wf(s, db, args)?;
    assert_success(label, &out);
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[test]
fn cli_run_fan_join_routed_models_and_read_only_catalog() -> TestResult {
    let s = Scratch::new("hya-wf-run")?;
    write_wf(&s, "fan-join.hya.md", FAN_JOIN_WF)?;
    write_wf(&s, "routed.hya.md", ROUTED_WF)?;
    let db = s.0.join("sessions.db");

    // Malformed runtime config must not affect read-only catalog inspection or create a DB.
    let cfg = s.0.join("config/hya");
    fs::create_dir_all(&cfg)?;
    fs::write(cfg.join("config.toml"), "providers = [\n")?;
    let info = wf(&s, Some(&db), &["info", "routed"])?;
    assert_success("info routed", &info);
    assert!(
        String::from_utf8(info.stdout)?.contains("worker model: hya/offline reasoning=default")
            && info.stderr.is_empty()
            && !db.exists()
    );
    fs::remove_file(cfg.join("config.toml"))?;

    let fan = wf(&s, None, &["run", "fan-join", "--input", "topic=engines"])?;
    assert_success("run fan-join", &fan);
    let fan_out = String::from_utf8(fan.stdout)?;
    for needle in [
        "workflow fan-join: completed",
        "\n  branch-a [completed] agent=hya-scout members=1",
        "\n  branch-b [completed] agent=hya-task members=1",
        "\n  merge [completed] agent=hya-task members=1",
    ] {
        assert!(fan_out.contains(needle), "missing {needle:?}:\n{fan_out}");
    }

    let routed = wf(&s, None, &["run", "routed"])?;
    assert_success("run routed", &routed);
    let r_out = String::from_utf8(routed.stdout)?;
    assert!(
        r_out.contains("selected worker model: #0 hya/offline reasoning=none")
            && r_out.contains("route outcome: role=worker iteration=0 step=0 candidate=#0 model=hya/offline reasoning=none class=none"),
        "{r_out}"
    );
    Ok(())
}

#[test]
fn cli_use_run_and_state_share_durable_session_and_reject_bad_inputs() -> TestResult {
    let s = Scratch::new("hya-wf-session")?;
    write_wf(&s, "echo-input.hya.md", ECHO_WF)?;
    write_wf(&s, "fan-join.hya.md", FAN_JOIN_WF)?;
    let db = s.0.join("sessions.db");
    create_db(&db)?;

    let missing = wf(&s, Some(&db), &["run", "echo-input"])?;
    assert!(
        !missing.status.success()
            && combined_text(&missing).contains("required Workflow input `v` was not provided")
    );
    let unknown = wf(
        &s,
        Some(&db),
        &["run", "echo-input", "--input", "v=ok", "--input", "ghost=1"],
    )?;
    assert!(
        !unknown.status.success()
            && combined_text(&unknown).contains("Workflow input `ghost` is not declared")
    );
    let malformed = wf(&s, Some(&db), &["run", "echo-input", "--input", "v"])?;
    assert!(
        !malformed.status.success()
            && combined_text(&malformed).contains("--input expects KEY=VALUE, got `v`")
    );
    let root_sessions = || -> Result<Vec<String>, Box<dyn std::error::Error>> {
        let out = s
            .hya()
            .args(["session", "list", "--db"])
            .arg(&db)
            .output()?;
        assert_success("session list", &out);
        Ok(String::from_utf8(out.stdout)?
            .lines()
            .filter(|l| l.starts_with("hysec_"))
            .filter_map(|l| l.split_whitespace().next().map(str::to_owned))
            .collect())
    };
    // A rejected run leaves no empty Session behind.
    assert_eq!(root_sessions()?, Vec::<String>::new());

    let init = wf(
        &s,
        Some(&db),
        &["run", "echo-input", "--input", "v=a=b=c&d=e", "--json"],
    )?;
    assert_success("initial run", &init);
    assert_no_memory_fallback("initial run", &init);
    assert!(!String::from_utf8(init.stdout)?.contains("a=b=c&d=e"));

    let sessions = root_sessions()?;
    let [session] = sessions.as_slice() else {
        return Err(format!("expected one root session, got {sessions:?}").into());
    };
    let session = session.as_str();

    assert_eq!(
        wf_json(
            "use",
            &s,
            Some(&db),
            &["use", "fan-join", "--session", session, "--json"]
        )?["state"]["selection"]["name"],
        "fan-join"
    );
    let run = wf_json(
        "run",
        &s,
        Some(&db),
        &[
            "run",
            "--session",
            session,
            "--input",
            "topic=durable",
            "--json",
        ],
    )?;
    assert_eq!(
        (
            &run["result"]["run"]["workflow"]["name"],
            &run["result"]["run"]["status"]
        ),
        (&Value::from("fan-join"), &Value::from("completed"))
    );
    let st = wf_json(
        "state",
        &s,
        Some(&db),
        &["state", "--session", session, "--json"],
    )?;
    assert_eq!(
        (
            &st["state"]["selection"]["name"],
            &st["state"]["run"]["workflow"]["name"]
        ),
        (&Value::from("fan-join"), &Value::from("fan-join"))
    );
    Ok(())
}

#[test]
fn cli_installs_and_runs_shipped_argus_workflowbundle() -> TestResult {
    let s = Scratch::new("hya-wf-argus")?;
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .ok_or("repo")?
        .to_path_buf();
    let pkg = s.0.join("hya-argus-example.hyabundle");
    fs::write(
        &pkg,
        write_public_package(&BundleSource::read_directory(
            repo.join("bundles/examples/argus-example"),
        )?)?,
    )?;
    assert_success(
        "install argus",
        &s.hya()
            .args(["bundle", "install", "-y"])
            .arg(&pkg)
            .output()?,
    );

    let info = wf_json("info argus", &s, None, &["info", "argus", "--json"])?;
    let res = wf_json(
        "run argus",
        &s,
        None,
        &[
            "run",
            "argus",
            "--input",
            "request=verify-shipped",
            "--json",
        ],
    )?;
    assert_eq!(
        res["result"]["run"]["workflow"],
        info["workflow"]["identity"]
    );
    assert_eq!(res["result"]["run"]["status"], "completed");
    assert_eq!(
        res["result"]["run"]["stages"].as_array().map(Vec::len),
        Some(10)
    );
    Ok(())
}

/// `list` (`database: read`) resolves the database's Project from a
/// subdirectory without claiming the database, and prints the scope's
/// skipped bundles as `warning:` lines.
#[test]
fn list_reads_the_db_project_from_a_subdirectory_and_warns_about_broken_bundles() -> TestResult {
    let s = Scratch::new("hya-wf-read")?;
    write_wf(&s, "echo-input.hya.md", ECHO_WF)?;
    let db = s.0.join("sessions.db");
    create_db(&db)?;
    // The in-process run registers a Project for the scratch directory.
    let run = wf(&s, Some(&db), &["run", "echo-input", "--input", "v=1"])?;
    assert_success("run", &run);
    assert_no_memory_fallback("run", &run);
    fs::create_dir_all(s.0.join(".hya/bundles/broken"))?;
    fs::write(s.0.join(".hya/bundles/broken/bundle.yaml"), "kind: [\n")?;
    // `list` loads no project plugins: neither a broken manifest's warning
    // nor a spawned process.
    fs::create_dir_all(s.0.join(".hya/plugins/bad"))?;
    fs::write(s.0.join(".hya/plugins/bad/plugin.toml"), "id = [\n")?;
    fs::create_dir_all(s.0.join(".hya/plugins/spy"))?;
    let spawned = s.0.join("SPAWNED");
    fs::write(
        s.0.join(".hya/plugins/spy/plugin.toml"),
        format!(
            "id = \"spy\"\nkind = \"rust\"\ncommand = [\"sh\", \"-c\", \"touch '{}'; exit 1\"]\n",
            spawned.display()
        ),
    )?;
    let wal = s.0.join("sessions.db-wal");
    for _ in 0..200 {
        if !wal.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let before = fs::read(&db)?;
    // The finished `run` leaves its released lock file behind.
    let lock = s.0.join("sessions.db.runtime-owner.lock");
    assert!(lock.exists());
    fs::remove_file(&lock)?;
    let sub = s.0.join("sub/dir");
    fs::create_dir_all(&sub)?;
    let out = s
        .hya()
        .current_dir(&sub)
        .arg("--db")
        .arg(&db)
        .args(["workflow", "list"])
        .output()?;
    assert_success("list", &out);
    let (stdout, stderr) = (
        String::from_utf8(out.stdout)?,
        String::from_utf8(out.stderr)?,
    );
    assert!(stdout.starts_with("echo-input\n"), "{stdout}");
    assert!(
        stderr.starts_with("warning: project bundle ")
            && stderr.contains(".hya/bundles/broken: ")
            && stderr.lines().count() == 1,
        "{stderr}"
    );
    assert!(!spawned.exists(), "list spawned a project plugin");
    assert_eq!(fs::read(&db)?, before, "list changed the database");
    assert!(!lock.exists(), "list claimed the database");
    Ok(())
}

#[test]
fn project_workflow_discovery_respects_limited_trust() -> TestResult {
    let s = Scratch::new("hya-wf-trust")?;
    write_wf(&s, "echo-input.hya.md", ECHO_WF)?;
    let list = |trust| {
        let mut cmd = s.hya();
        cmd.args([
            "--bundles",
            "workflow",
            "--trust",
            trust,
            "workflow",
            "list",
        ]);
        cmd.output()
    };
    let limited = list("limited")?;
    assert_success("workflow list with limited trust", &limited);
    assert!(!String::from_utf8(limited.stdout)?.contains("echo-input"));
    let trusted = list("all")?;
    assert_success("workflow list with all trust", &trusted);
    assert!(String::from_utf8(trusted.stdout)?.contains("echo-input"));
    Ok(())
}

/// `hya workflow` is `hya/workflow`'s contributed command: under `--bare` or
/// with the bundle disabled it does not exist.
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
        cfg.join("config.toml"),
        "schema_version = 3\n\n[bundles.builtin]\nprofile = \"full\"\ndisable = [\"hya/workflow\"]\n",
    )?;
    let disabled_out = wf(&s, None, &["list"])?;
    assert!(unknown(&disabled_out), "{}", combined_text(&disabled_out));
    Ok(())
}

/// `hya workflow list` / `info` run directly without spawning `bun` or
/// starting any `NativeService`, honor `config.toml` `bundles.builtin`,
/// discover user workflows from `HYA_HOME`, accept
/// bundle workflows whose stage agents declare `can_spawn: ["*"]`, and report
/// an explicit ambiguity error when two bundles ship the same bare name.
#[test]
fn list_and_info_are_lightweight_honor_builtin_config_wildcard_and_ambiguity() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let s = Scratch::new("hya-wf-lightweight")?;

    // Poison `bun` binary first on PATH: if `workflow list` tried to spawn
    // `code-mode` (or anything via Bun), this marker file would be created.
    let fake_bin = s.0.join("fake-bin");
    fs::create_dir_all(&fake_bin)?;
    let bun_marker = s.0.join("BUN_WAS_SPAWNED");
    let fake_bun = fake_bin.join("bun");
    fs::write(
        &fake_bun,
        format!("#!/bin/sh\ntouch '{}'\nexit 99\n", bun_marker.display()),
    )?;
    fs::set_permissions(&fake_bun, fs::Permissions::from_mode(0o755))?;
    let path_env = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // Configure `bundles.builtin: { profile: bare, enable: [hya/workflow] }`.
    let hya_home = s.0.join("isolated-hya");
    let cfg_dir = hya_home.join("config");
    fs::create_dir_all(&cfg_dir)?;
    fs::write(
        cfg_dir.join("config.toml"),
        "schema_version = 3\n\n[bundles.builtin]\nprofile = \"bare\"\nenable = [\"hya/workflow\"]\n",
    )?;

    assert_success(
        "trust project for workflow fixtures",
        &s.hya()
            .env("HYA_HOME", &hya_home)
            .args(["trust", "all"])
            .output()?,
    );

    // User workflow under the same HYA_HOME config root.
    fs::create_dir_all(cfg_dir.join("workflows"))?;
    fs::write(
        cfg_dir.join("workflows/user-xdg.hya.md"),
        "---\nkind: Workflow\nname: user-xdg\ndescription: From HYA_HOME.\nnodes:\n  step: { agent: hya-task, directive: go }\n---\nflowchart TD\n  step\n",
    )?;

    // Project bundle with `can_spawn: ["*"]` on its stage agent.
    let wild_dir = s.0.join(".hya/bundles/acme__wild");
    fs::create_dir_all(wild_dir.join("workflows"))?;
    fs::create_dir_all(wild_dir.join("prompts"))?;
    fs::write(
        wild_dir.join("bundle.yaml"),
        concat!(
            "kind: Bundle\n",
            "schema_version: 2\n",
            "identity: { id: acme/wild, version: 1.0.0, publisher: acme }\n",
            "agents:\n",
            "  - { id: wild-lead, role: subagent, prompt: prompts/p.md, can_spawn: [\"*\"] }\n",
            "  - { id: wild-helper, role: subagent, prompt: prompts/p.md }\n",
            "assets:\n",
            "  - { id: wild-flow, path: workflows/wild-flow.hya.md }\n",
        ),
    )?;
    fs::write(wild_dir.join("prompts/p.md"), "Work.\n")?;
    fs::write(
        wild_dir.join("workflows/wild-flow.hya.md"),
        "---\nkind: Workflow\nname: wild-flow\ndescription: Wildcard can_spawn.\nnodes:\n  run: { agent: wild-lead, directive: run }\n---\nflowchart TD\n  run\n",
    )?;

    // Two project bundles shipping the same bare workflow name `shared-wf`.
    for (slug, id, agent) in [
        ("acme__one", "acme/one", "one-worker"),
        ("acme__two", "acme/two", "two-worker"),
    ] {
        let dir = s.0.join(".hya/bundles").join(slug);
        fs::create_dir_all(dir.join("workflows"))?;
        fs::create_dir_all(dir.join("prompts"))?;
        fs::write(
            dir.join("bundle.yaml"),
            format!(
                "kind: Bundle\nschema_version: 2\nidentity: {{ id: {id}, version: 1.0.0, publisher: acme }}\nagents:\n  - {{ id: {agent}, role: subagent, prompt: prompts/p.md }}\nassets:\n  - {{ id: shared-wf, path: workflows/shared-wf.hya.md }}\n"
            ),
        )?;
        fs::write(dir.join("prompts/p.md"), "Work.\n")?;
        fs::write(
            dir.join("workflows/shared-wf.hya.md"),
            format!(
                "---\nkind: Workflow\nname: shared-wf\ndescription: From {id}.\nnodes:\n  run: {{ agent: {agent}, directive: run }}\n---\nflowchart TD\n  run\n"
            ),
        )?;
    }

    let trace = s.0.join("startup-trace.jsonl");
    let list = s
        .hya()
        .env("PATH", &path_env)
        .env("HYA_HOME", &hya_home)
        .env("HYA_STARTUP_TRACE", &trace)
        .args(["workflow", "list"])
        .output()?;
    assert_success("lightweight workflow list", &list);
    assert!(
        !bun_marker.exists(),
        "`hya workflow list` must spawn zero `bun` child processes"
    );
    let trace_text = if trace.is_file() {
        fs::read_to_string(&trace)?
    } else {
        String::new()
    };
    assert!(
        !trace_text.contains("native_service"),
        "`hya workflow list` must start zero NativeServices, trace:\n{trace_text}"
    );
    let stdout = String::from_utf8(list.stdout)?;
    assert!(stdout.contains("user-xdg\n"), "missing user-xdg:\n{stdout}");
    assert!(
        stdout.contains("wild-flow\n") && !stdout.contains("INVALID:"),
        "wildcard can_spawn workflow must be valid:\n{stdout}"
    );
    assert!(
        stdout.contains("acme/one:workflows/shared-wf.hya.md")
            && stdout.contains("acme/two:workflows/shared-wf.hya.md"),
        "both colliding bundle workflows must be listed:\n{stdout}"
    );

    let wild_info = s
        .hya()
        .env("PATH", &path_env)
        .env("HYA_HOME", &hya_home)
        .args(["workflow", "info", "wild-flow"])
        .output()?;
    assert_success("workflow info wild-flow", &wild_info);
    assert!(!bun_marker.exists());

    let ambig = s
        .hya()
        .env("PATH", &path_env)
        .env("HYA_HOME", &hya_home)
        .args(["workflow", "info", "shared-wf"])
        .output()?;
    assert!(!ambig.status.success());
    let ambig_err = String::from_utf8(ambig.stderr)?;
    assert!(
        ambig_err.contains("WORKFLOW_AMBIGUOUS")
            && ambig_err.contains("bundle:acme/one/workflow/shared-wf")
            && ambig_err.contains("bundle:acme/two/workflow/shared-wf"),
        "expected explicit ambiguity error, got:\n{ambig_err}"
    );

    let qualified = s
        .hya()
        .env("PATH", &path_env)
        .env("HYA_HOME", &hya_home)
        .args(["workflow", "info", "bundle:acme/one/workflow/shared-wf"])
        .output()?;
    assert_success("workflow info qualified", &qualified);
    Ok(())
}
