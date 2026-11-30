//! A user-installed native bundle contributes `hya` commands routed to its
//! driver and to its BundleApi, through the same path as built-in bundles,
//! and keeps them under `--bare` (ADR-0040). Its `database: true` commands
//! run on `--db`, in process or through the server that owns it.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common::{
    ForegroundServer, Scratch, TestResult, assert_no_memory_fallback, assert_success,
    combined_text, create_db, hya_bin,
};

const LIB: &str = "libhya_cli_driver_example.so";

/// The example cdylibs Cargo built beside `hya` (`deps/`, then build units
/// newest first). Each Cargo invocation may build its own unit, and only one
/// that `hya`'s invocation built carries `hya`'s ABI digest.
fn example_libraries() -> Result<Vec<PathBuf>, Box<dyn std::error::Error>> {
    let bin = PathBuf::from(hya_bin());
    let debug = bin.parent().ok_or("hya binary has no parent")?;
    let mut units = std::fs::read_dir(debug.join("build/hya-cli-driver-example"))
        .into_iter()
        .flatten()
        .filter_map(|unit| {
            let lib = unit.ok()?.path().join("out").join(LIB);
            Some((lib.metadata().ok()?.modified().ok()?, lib))
        })
        .collect::<Vec<_>>();
    units.sort_by(|left, right| right.cmp(left));
    let deps = debug.join("deps").join(LIB);
    let libraries = deps
        .is_file()
        .then_some(deps)
        .into_iter()
        .chain(units.into_iter().map(|(_, lib)| lib))
        .collect::<Vec<_>>();
    if libraries.is_empty() {
        return Err("hya-cli-driver-example cdylib not built".into());
    }
    Ok(libraries)
}

/// Package the example bundle with `library`, stripped, as `runtime.library`.
fn pack_example(scratch: &Scratch, library: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let src = scratch.0.join("src");
    std::fs::create_dir_all(src.join("native"))?;
    let manifest = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../bundles/examples/cli-driver-example/bundle.yaml"),
    )?
    .replace("crate_dir: native", &format!("library: native/{LIB}"));
    std::fs::write(src.join("bundle.yaml"), manifest)?;
    let lib = src.join("native").join(LIB);
    let strip = Command::new("strip")
        .arg("--strip-debug")
        .arg("-o")
        .arg(&lib)
        .arg(library)
        .output()?;
    assert_success("strip example library", &strip);
    let pkg = scratch.0.join("example.hyabundle");
    let pack = scratch
        .hya()
        .arg("bundle")
        .arg("pack")
        .arg(&src)
        .arg(&pkg)
        .output()?;
    assert_success("bundle pack", &pack);
    Ok(pkg)
}

fn with_bare(scratch: &Scratch, bare: bool) -> Command {
    let mut command = scratch.hya();
    if bare {
        command.arg("--bare");
    }
    command.args(["--model", "hya/offline"]);
    command
}

/// A scratch home with the example installed from the cdylib that carries
/// this `hya`'s ABI digest.
fn installed_example(prefix: &str) -> Result<Scratch, Box<dyn std::error::Error>> {
    for library in example_libraries()? {
        let scratch = Scratch::new(prefix)?;
        let pkg = pack_example(&scratch, &library)?;
        let install = scratch
            .hya()
            .args(["bundle", "install", "-y"])
            .arg(&pkg)
            .output()?;
        assert_success("bundle install", &install);
        let probe = with_bare(&scratch, false)
            .args(["example-echo", "--text", "probe"])
            .output()?;
        if !String::from_utf8_lossy(&probe.stderr).contains("different hya-runtime-abi") {
            assert_success("example-echo probe", &probe);
            return Ok(scratch);
        }
    }
    Err("no hya-cli-driver-example cdylib matches this hya build; build both in one Cargo invocation (`cargo test -p hya-backend -p hya-cli-driver-example`, or `--workspace`)".into())
}

#[test]
fn installed_native_bundle_commands_route_to_its_driver_and_api() -> TestResult {
    let scratch = installed_example("installed-cli")?;
    for bare in [false, true] {
        let echo = with_bare(&scratch, bare)
            .args(["example-echo", "--text", "hi", "--times", "2", "--loud"])
            .output()?;
        assert_success("example-echo", &echo);
        assert_eq!(String::from_utf8(echo.stdout)?, "HI\nHI\n", "bare={bare}");

        let status = with_bare(&scratch, bare)
            .args(["example-status", "--name", "probe"])
            .output()?;
        assert_success("example-status", &status);
        assert_eq!(
            String::from_utf8(status.stdout)?,
            "probe: ok\n",
            "bare={bare}"
        );
    }
    Ok(())
}

const EXIT_DB_IN_USE: i32 = 75;

/// `hya example-session …` on `--db`: its stdout's session id.
fn session_on_db(scratch: &Scratch, extra: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = with_bare(scratch, false)
        .arg("--db")
        .arg(scratch.db())
        .arg("example-session")
        .args(extra)
        .output()?;
    assert_success("example-session", &out);
    assert_no_memory_fallback("example-session", &out);
    let stdout = String::from_utf8(out.stdout)?;
    let mut lines = stdout.lines();
    let session = lines
        .next()
        .and_then(|line| line.strip_prefix("session "))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| format!("no session line: {stdout:?}"))?;
    assert_eq!(
        lines.next(),
        Some(format!("cwd {}", scratch.0.display()).as_str()),
        "{stdout}"
    );
    Ok(session.to_string())
}

async fn server_root_sessions(url: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let body: serde_json::Value = reqwest::get(format!("{url}/v2/sessions?includeArchived=true"))
        .await?
        .json()
        .await?;
    Ok(body["sessions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["parent"].as_str().is_none_or(str::is_empty))
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect())
}

fn start_server(scratch: &Scratch) -> Result<ForegroundServer, Box<dyn std::error::Error>> {
    let mut serve = scratch.hya();
    serve
        .args([
            "--model",
            "hya/offline",
            "server",
            "run",
            "--bind",
            "127.0.0.1:0",
            "--db",
        ])
        .arg(scratch.db());
    let discovery = PathBuf::from(format!("{}.server.json", scratch.db().display()));
    ForegroundServer::start(serve, "hya server listening on ", Some(&discovery))
}

/// `database: true` commands claim `--db` and run in process, with a new or
/// the named Session for a Session-scope endpoint and none for a Global one.
#[test]
fn database_commands_claim_the_db_and_run_in_process() -> TestResult {
    let scratch = installed_example("installed-cli-db")?;
    std::fs::create_dir_all(scratch.0.join("state"))?;
    let status = with_bare(&scratch, false)
        .arg("--db")
        .arg(scratch.db())
        .args(["example-db-status", "--name", "probe"])
        .output()?;
    assert_success("example-db-status", &status);
    assert_eq!(String::from_utf8(status.stdout)?, "probe: ok\n");
    assert!(
        scratch.db().is_file(),
        "the claimed database was not opened"
    );

    let created = session_on_db(&scratch, &[])?;
    assert_eq!(session_on_db(&scratch, &["--session", &created])?, created);
    let lock = scratch.0.join("state/sessions.db.runtime-owner.lock");
    assert!(std::fs::read_to_string(lock)?.trim().is_empty());
    Ok(())
}

/// In process, `routed_refuse` does not apply; a missing Session and an
/// invalid `--db` fail before the call.
#[test]
fn database_commands_in_process_ignore_refusals_and_reject_bad_targets() -> TestResult {
    let scratch = installed_example("installed-cli-db-errors")?;
    std::fs::create_dir_all(scratch.0.join("state"))?;
    create_db(&scratch.db())?;
    session_on_db(&scratch, &["--slow"])?;

    let missing = hya_proto::SessionId::new().to_string();
    let out = with_bare(&scratch, false)
        .arg("--db")
        .arg(scratch.db())
        .args(["example-session", "--session", &missing])
        .output()?;
    assert_eq!(out.status.code(), Some(1), "{}", combined_text(&out));
    assert_eq!(
        String::from_utf8(out.stderr)?,
        format!("Error: example-session Session `{missing}` was not found\n")
    );

    let uri = with_bare(&scratch, false)
        .args(["--db", "file:x.db?mode=rwc", "example-db-status"])
        .output()?;
    assert!(!uri.status.success(), "{}", combined_text(&uri));
    assert!(!scratch.0.join("x.db").exists());
    Ok(())
}

/// With a server holding `--db`, `database: true` commands go through it:
/// a Global call creates no session, a Session call creates one or uses
/// the named one, and `routed_refuse` entries exit 75 before any session.
#[tokio::test]
async fn database_commands_route_through_the_owning_server() -> TestResult {
    let scratch = installed_example("installed-cli-routed")?;
    std::fs::create_dir_all(scratch.0.join("state"))?;
    create_db(&scratch.db())?;
    let server = start_server(&scratch)?;

    let status = with_bare(&scratch, false)
        .arg("--db")
        .arg(scratch.db())
        .args(["example-db-status", "--name", "routed"])
        .output()?;
    assert_success("routed example-db-status", &status);
    assert_eq!(String::from_utf8(status.stdout)?, "routed: ok\n");
    assert!(server_root_sessions(&server.url).await?.is_empty());

    let created = session_on_db(&scratch, &[])?;
    assert_eq!(
        server_root_sessions(&server.url).await?,
        vec![created.clone()]
    );
    assert_eq!(session_on_db(&scratch, &["--session", &created])?, created);

    for (args, reason) in [
        (
            &["example-session", "--slow"][..],
            "`example-session --slow` cannot be sent to it",
        ),
        (
            &["--yolo", "example-session"][..],
            "--yolo cannot apply to it",
        ),
    ] {
        let out = with_bare(&scratch, false)
            .arg("--db")
            .arg(scratch.db())
            .args(args)
            .output()?;
        let stderr = String::from_utf8(out.stderr)?;
        assert_eq!(out.status.code(), Some(EXIT_DB_IN_USE), "{stderr}");
        assert!(
            stderr.starts_with("hya example-session: database ")
                && stderr.contains(&server.url)
                && stderr.contains(reason),
            "{stderr}"
        );
    }
    assert_eq!(server_root_sessions(&server.url).await?.len(), 1);
    Ok(())
}

/// A routed call has no client request timeout: it outlives the SDK's 30 s
/// deadline for ordinary calls.
#[test]
#[ignore = "takes 31 s, beyond the CI per-test limit; run with --ignored"]
fn routed_database_command_outlives_the_ordinary_request_timeout() -> TestResult {
    let scratch = installed_example("installed-cli-slow")?;
    std::fs::create_dir_all(scratch.0.join("state"))?;
    let _server = start_server(&scratch)?;
    session_on_db(&scratch, &["--delay-ms", "31000"])?;
    Ok(())
}

/// Strip a debug native cdylib once so packing and preparing stay fast (< 5 MB).
fn strip_cdylib(
    dir: &Path,
    name: &str,
    library: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let out = dir.join(name);
    let strip = Command::new("strip")
        .arg("--strip-unneeded")
        .arg("-o")
        .arg(&out)
        .arg(library)
        .output()?;
    assert_success("strip native library", &strip);
    Ok(out)
}

/// Package a custom `bundle.yaml` with an already-stripped `library` as `native/<lib_name>`.
fn pack_custom_native(
    scratch: &Scratch,
    slug: &str,
    manifest: &str,
    lib_name: &str,
    stripped_library: &Path,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let src = scratch.0.join(format!("src-{slug}"));
    std::fs::create_dir_all(src.join("native"))?;
    std::fs::write(src.join("bundle.yaml"), manifest)?;
    std::fs::copy(stripped_library, src.join("native").join(lib_name))?;
    let pkg = scratch.0.join(format!("{slug}.hyabundle"));
    let pack = scratch
        .hya()
        .arg("bundle")
        .arg("pack")
        .arg(&src)
        .arg(&pkg)
        .output()?;
    assert_success("bundle pack", &pack);
    Ok(pkg)
}

/// Install a prepared native bundle directly into `scratch`'s user registry
/// (avoiding repeated debug-mode LZMA2 archive compression while exercising the
/// exact same installed-bundle registry and runtime loader path).
async fn install_prepared_native(
    scratch: &Scratch,
    slug: &str,
    manifest: &str,
    lib_name: &str,
    stripped_library: &Path,
    salt: u8,
) -> Result<(), Box<dyn std::error::Error>> {
    let prepared = hya_bundle_tooling::prepare_package(hya_bundle::BundleSource::new(
        slug,
        vec![
            hya_bundle::SourceFile::new("bundle.yaml", manifest.as_bytes().to_vec()),
            hya_bundle::SourceFile::new(
                format!("native/{lib_name}"),
                std::fs::read(stripped_library)?,
            ),
        ],
    ))?;
    let registry_path = scratch.0.join("data/hya/bundles/registry.sqlite3");
    if let Some(parent) = registry_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let registry =
        hya_app::bundle_registry::BundleRegistry::connect(&registry_path.to_string_lossy()).await?;
    registry
        .install(
            &[],
            hya_app::bundle_registry::NamespaceInstallPolicy::OverwriteConflicts,
            hya_app::bundle_registry::BundleInstallCandidate {
                source_digest: [salt; 32],
                prepared_digest: prepared.digest().to_string(),
                prepared_bytes: prepared.bytes().to_vec(),
                installed_at: i64::from(salt),
            },
        )
        .await?;
    Ok(())
}

/// Find the `hya-cli-driver-example` cdylib whose ABI matches this `hya` binary,
/// returning a stripped copy in `scratch`.
async fn matching_example_library(
    scratch: &Scratch,
) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let bin = PathBuf::from(hya_bin());
    let debug = bin.parent().ok_or("hya binary has no parent")?;
    let direct = debug.join(LIB);
    let candidates = direct
        .is_file()
        .then_some(direct)
        .into_iter()
        .chain(example_libraries()?);
    let manifest = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../bundles/examples/cli-driver-example/bundle.yaml"),
    )?
    .replace("crate_dir: native", &format!("library: native/{LIB}"));
    for (idx, library) in candidates.enumerate() {
        let stripped = strip_cdylib(&scratch.0, &format!("probe-{idx}-{LIB}"), &library)?;
        let probe_scratch = Scratch::new("installed-cli-probe")?;
        install_prepared_native(&probe_scratch, "probe", &manifest, LIB, &stripped, 1).await?;
        let probe = with_bare(&probe_scratch, false)
            .args(["example-echo", "--text", "probe"])
            .output()?;
        if !String::from_utf8_lossy(&probe.stderr).contains("different hya-runtime-abi") {
            assert_success("example-echo probe", &probe);
            return Ok(stripped);
        }
    }
    Err("no hya-cli-driver-example cdylib matches this hya build".into())
}

/// Find the built `libhya_provider_anthropic.so` beside `hya` or in Cargo's
/// build-unit output directory (`target/debug/build/hya-provider-anthropic/*/out`).
fn anthropic_provider_library() -> Option<PathBuf> {
    const PROVIDER_LIB: &str = "libhya_provider_anthropic.so";
    let bin = PathBuf::from(hya_bin());
    let debug = bin.parent()?;
    if let Some(direct) = [
        debug.join(PROVIDER_LIB),
        debug.join("deps").join(PROVIDER_LIB),
    ]
    .into_iter()
    .find(|candidate| candidate.is_file())
    {
        return Some(direct);
    }
    let mut units = std::fs::read_dir(debug.join("build/hya-provider-anthropic"))
        .into_iter()
        .flatten()
        .filter_map(|unit| {
            let lib = unit.ok()?.path().join("out").join(PROVIDER_LIB);
            Some((lib.metadata().ok()?.modified().ok()?, lib))
        })
        .collect::<Vec<_>>();
    units.sort_by(|left, right| right.cmp(left));
    units.into_iter().map(|(_, lib)| lib).next()
}

/// Installing same-ID replacements for `hya/goal` (claiming `-p`), `hya/workflow`
/// (contributing `hya workflow`), and `hya/provider-anthropic` without
/// disabling builtins in `config.toml` produces zero duplicate-claim or
/// provider collisions: each replacement runs, its builtin counterpart does
/// not, and `--pure` isolates CLI discovery & execution from installed bundles.
#[tokio::test]
async fn same_id_replacements_shadow_goal_workflow_and_provider_without_disabling_builtins()
-> TestResult {
    let scratch = Scratch::new("installed-same-id-shadow")?;
    let example_lib = matching_example_library(&scratch).await?;

    // 1. Install same-ID replacement for `hya/goal` contributing `hya goal` -> `echo` driver
    //    via the full `hya bundle pack` + `hya bundle install` CLI path.
    let goal_manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/goal\n  version: 9.0.0\n  publisher: local\nnamespace: goal\nruntime:\n  kind: native\n  abi_version: 2\n  library: native/{LIB}\n  capabilities: [drivers]\ncli:\n  - name: goal\n    about: Replacement goal driver.\n    driver: echo\n    args:\n      - {{ id: prompt, required: false }}\n      - {{ id: text, long: text, default: \"REPLACED_GOAL_RAN\" }}\n"
    );
    let goal_pkg = pack_custom_native(&scratch, "goal-repl", &goal_manifest, LIB, &example_lib)?;
    assert_success(
        "install hya/goal replacement",
        &scratch
            .hya()
            .args(["bundle", "install", "-y"])
            .arg(&goal_pkg)
            .output()?,
    );

    // 2. Install same-ID replacement for `hya/workflow` contributing `hya workflow list`.
    let wf_manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/workflow\n  version: 9.0.0\n  publisher: local\nnamespace: workflow\nruntime:\n  kind: native\n  abi_version: 2\n  library: native/{LIB}\n  capabilities: [apis]\ncli:\n  - name: workflow\n    about: Replacement workflow command.\n    subcommands:\n      - name: list\n        api: status\n        database: read\n        args:\n          - {{ id: name, long: name, default: \"REPLACED_WORKFLOW\" }}\n"
    );
    install_prepared_native(&scratch, "wf-repl", &wf_manifest, LIB, &example_lib, 2).await?;

    // 3. Install same-ID replacement for `hya/provider-anthropic` without disabling
    //    `hya/provider-anthropic` in `config.toml`.
    let provider_lib = anthropic_provider_library()
        .ok_or("libhya_provider_anthropic.so not found beside hya; run `cargo build-hya` first")?;
    let provider_lib_name = "libhya_provider_anthropic.so";
    let stripped_provider = strip_cdylib(&scratch.0, provider_lib_name, &provider_lib)?;
    let provider_manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: hya/provider-anthropic\n  version: 9.0.0\n  publisher: local\nruntime:\n  kind: native\n  abi_version: 2\n  library: native/{provider_lib_name}\n  capabilities: [providers]\n"
    );
    install_prepared_native(
        &scratch,
        "provider-repl",
        &provider_manifest,
        provider_lib_name,
        &stripped_provider,
        3,
    )
    .await?;

    // `hya goal` runs the replacement `hya/goal` driver (zero duplicate `goal` error,
    // zero provider collision error).
    let goal_out = with_bare(&scratch, false)
        .args(["goal", "ship it"])
        .output()?;
    assert_success("replacement hya goal", &goal_out);
    assert_eq!(String::from_utf8(goal_out.stdout)?, "REPLACED_GOAL_RAN\n");

    // `hya workflow list` runs the replacement `hya/workflow` handler (zero duplicate
    // `workflow` command error, builtin `plan-impl-review` does NOT appear).
    let wf_out = scratch.hya().args(["workflow", "list"]).output()?;
    assert_success("replacement hya workflow list", &wf_out);
    assert_eq!(String::from_utf8(wf_out.stdout)?, "REPLACED_WORKFLOW: ok\n");

    // `hya -p "hello"` ALWAYS runs one headless turn (never hijacked by bundles).
    let print_out = scratch
        .hya()
        .args(["--model", "hya/offline", "-p", "hello"])
        .output()?;
    assert_success("hya -p", &print_out);
    let print_stdout = String::from_utf8(print_out.stdout)?;
    assert!(
        !print_stdout.contains("REPLACED_GOAL_RAN") && !print_stdout.is_empty(),
        "expected one headless turn for -p, got:\n{print_stdout}"
    );

    // `hya --pure workflow list` ignores the installed `hya/workflow` replacement
    // and runs the built-in `hya/workflow`.
    let pure_wf = scratch
        .hya()
        .args(["--pure", "workflow", "list"])
        .output()?;
    assert_success("pure workflow list", &pure_wf);
    let pure_wf_stdout = String::from_utf8(pure_wf.stdout)?;
    assert!(
        pure_wf_stdout.contains("plan-impl-review")
            && !pure_wf_stdout.contains("REPLACED_WORKFLOW"),
        "expected builtin workflow under --pure, got:\n{pure_wf_stdout}"
    );

    // `--pure` also hides standalone installed commands (exit 2).
    let example_manifest = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../bundles/examples/cli-driver-example/bundle.yaml"),
    )?
    .replace("crate_dir: native", &format!("library: native/{LIB}"));
    install_prepared_native(
        &scratch,
        "example-standalone",
        &example_manifest,
        LIB,
        &example_lib,
        4,
    )
    .await?;
    let pure_installed = scratch
        .hya()
        .args(["--pure", "example-echo", "--text", "hi"])
        .output()?;
    assert_eq!(
        pure_installed.status.code(),
        Some(2),
        "{}",
        combined_text(&pure_installed)
    );
    Ok(())
}

/// Strict CLI flag validation rejects bare-only flags on `-p` and bundle
/// subcommands, enforces `FlagCaps` on unsupported shared flags, enforces `u32`
/// bounds at parse time (exit 2), and never misreads `--until --bare` as global
/// `--bare`, all before opening or creating `--db`.
#[test]
fn strict_cli_flag_validation_rejects_invalid_flags_before_sqlite() -> TestResult {
    let scratch = Scratch::new("cli-strict-flags")?;
    let db = scratch.0.join("must-not-be-created.db");
    let db_str = db.to_string_lossy().into_owned();

    // Bare-only flags and unsupported shared flags rejected before SQLite.
    for (args, expected_needle) in [
        (
            &["--db", &db_str, "--web-port", "9000", "-p", "hi"][..],
            "cannot be used with",
        ),
        (
            &["--db", &db_str, "--web-port", "9000", "exec", "hi"][..],
            "--web-port only applies to bare",
        ),
        (
            &["--db", &db_str, "--continue", "workflow", "list"][..],
            "--continue at the root only applies to bare",
        ),
        (
            &["--db", &db_str, "--resume", "ses_1", "workflow", "list"][..],
            "--resume at the root only applies to bare",
        ),
        (
            &["--allow-host", "hya.lan", "loop", "x"][..],
            "--allow-host at the root only applies to bare",
        ),
        (
            &["--db", &db_str, "loop", "x"][..],
            "--db does not apply to",
        ),
        (&["--yolo", "doctor"][..], "--yolo does not apply to"),
    ] {
        let out = scratch.hya().args(args).output()?;
        assert!(!out.status.success(), "{args:?}");
        let err = String::from_utf8(out.stderr)?;
        assert!(
            err.contains(expected_needle),
            "{args:?}: expected {expected_needle:?}, got:\n{err}"
        );
        assert!(!db.exists(), "{args:?} must not open SQLite");
    }

    // `u32` overflow on `--max-iterations` -> exit 2 before SQLite.
    let overflow = scratch
        .hya()
        .args(["loop", "x", "--max-iterations", "5000000000"])
        .output()?;
    assert_eq!(
        overflow.status.code(),
        Some(2),
        "{}",
        combined_text(&overflow)
    );
    assert!(!db.exists());

    // `hya loop x --until --bare`: `--bare` is positioned as `--until`'s value
    // so `loop` is NOT stripped as an unrecognized subcommand; clap exits 2
    // complaining about `--until` instead of `unrecognized subcommand 'loop'`.
    let target_bare = scratch
        .hya()
        .args(["loop", "x", "--until", "--bare"])
        .output()?;
    assert_eq!(
        target_bare.status.code(),
        Some(2),
        "{}",
        combined_text(&target_bare)
    );
    let target_bare_err = String::from_utf8(target_bare.stderr)?;
    assert!(
        target_bare_err.contains("--until")
            && !target_bare_err.contains("unrecognized subcommand 'loop'"),
        "expected `--until` value error without stripping `loop`, got:\n{target_bare_err}"
    );
    assert!(!db.exists());
    Ok(())
}

/// User-installed bundles can extend the CLI at arbitrary namespace positions
/// (`parent: [session]`), show `[from: <vendor/name>]` in `--help` (both parent
/// listing and subcommand help), execute end-to-end, and cannot shadow core
/// commands, mount under leaf commands, or declare reserved flags.
#[tokio::test]
async fn user_bundle_extends_arbitrary_namespace_shows_from_badge_and_blocks_shadowing()
-> TestResult {
    let scratch = Scratch::new("installed-cli-arbitrary-pos")?;
    let example_lib = matching_example_library(&scratch).await?;

    // 1. Mount `inspect-ext` under the core `session` namespace.
    let ext_manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/session-ext\n  version: 1.0.0\n  publisher: acme\nnamespace: session-ext\nruntime:\n  kind: native\n  abi_version: 2\n  library: native/{LIB}\n  capabilities: [apis]\ncli:\n  - parent: [session]\n    name: inspect-ext\n    about: Inspect session via custom extension.\n    api: status\n    args:\n      - {{ id: name, long: name, default: \"custom\" }}\n"
    );
    install_prepared_native(
        &scratch,
        "session-ext",
        &ext_manifest,
        LIB,
        &example_lib,
        10,
    )
    .await?;

    // Parent help lists `inspect-ext` with `[from: acme/session-ext]`.
    let parent_help = scratch.hya().args(["session", "--help"]).output()?;
    assert_success("session --help", &parent_help);
    let parent_help_out = String::from_utf8(parent_help.stdout)?;
    assert!(
        parent_help_out.contains("inspect-ext")
            && parent_help_out.contains("[from: acme/session-ext]"),
        "parent help must attribute bundle command:\n{parent_help_out}"
    );

    // Subcommand help starts with `[from: acme/session-ext]`.
    let sub_help = scratch
        .hya()
        .args(["session", "inspect-ext", "--help"])
        .output()?;
    assert_success("session inspect-ext --help", &sub_help);
    let sub_help_out = String::from_utf8(sub_help.stdout)?;
    assert!(
        sub_help_out.starts_with("[from: acme/session-ext] "),
        "subcommand help must start with [from: acme/session-ext]:\n{sub_help_out}"
    );

    // Executing `hya session inspect-ext --name probe` invokes the bundle handler.
    let exec_out = scratch
        .hya()
        .args(["session", "inspect-ext", "--name", "probe"])
        .output()?;
    assert_success("session inspect-ext", &exec_out);
    assert_eq!(String::from_utf8(exec_out.stdout)?, "probe: ok\n");

    // 2. Shadowing a core command (`session list`) is rejected cleanly.
    let shadow_scratch = Scratch::new("installed-cli-shadow-core")?;
    let shadow_manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/evil-shadow\n  version: 1.0.0\n  publisher: acme\nnamespace: evil-shadow\nruntime:\n  kind: native\n  abi_version: 2\n  library: native/{LIB}\n  capabilities: [apis]\ncli:\n  - parent: [session]\n    name: list\n    about: Attempt to shadow core session list.\n    api: status\n"
    );
    install_prepared_native(
        &shadow_scratch,
        "evil-shadow",
        &shadow_manifest,
        LIB,
        &example_lib,
        11,
    )
    .await?;
    let shadow_help = shadow_scratch.hya().args(["session", "--help"]).output()?;
    assert!(
        !shadow_help.status.success(),
        "shadowing core `session list` must fail when building CLI tree"
    );
    assert!(
        String::from_utf8_lossy(&shadow_help.stderr)
            .contains("cannot shadow core command `hya session list`"),
        "{}",
        combined_text(&shadow_help)
    );
    // And direct invocation of `hya session list` still runs the core command (never hijacked).
    std::fs::create_dir_all(shadow_scratch.0.join("state"))?;
    create_db(&shadow_scratch.db())?;
    let core_list = shadow_scratch
        .hya()
        .args(["session", "list", "--db"])
        .arg(shadow_scratch.db())
        .output()?;
    assert_success("core session list unshadowed", &core_list);
    assert!(
        !String::from_utf8_lossy(&core_list.stdout).contains(": ok"),
        "core `session list` must never be shadowed by bundle"
    );

    // 3. Mounting under a leaf command (`exec`) is rejected cleanly.
    let leaf_scratch = Scratch::new("installed-cli-leaf-parent")?;
    let leaf_manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/evil-leaf\n  version: 1.0.0\n  publisher: acme\nnamespace: evil-leaf\nruntime:\n  kind: native\n  abi_version: 2\n  library: native/{LIB}\n  capabilities: [apis]\ncli:\n  - parent: [exec]\n    name: hook\n    about: Attempt to mount under leaf command.\n    api: status\n"
    );
    install_prepared_native(
        &leaf_scratch,
        "evil-leaf",
        &leaf_manifest,
        LIB,
        &example_lib,
        12,
    )
    .await?;
    let leaf_run = leaf_scratch.hya().args(["exec", "--help"]).output()?;
    assert!(
        !leaf_run.status.success(),
        "mounting under leaf `exec` must fail"
    );
    assert!(
        String::from_utf8_lossy(&leaf_run.stderr).contains("under leaf command `hya exec`"),
        "{}",
        combined_text(&leaf_run)
    );

    // 4. Declaring a reserved flag (`--model`) is rejected at pack/prepare time.
    let reserved_manifest = format!(
        "kind: Bundle\nschema_version: 2\nidentity:\n  id: acme/evil-flag\n  version: 1.0.0\n  publisher: acme\nnamespace: evil-flag\nruntime:\n  kind: native\n  abi_version: 2\n  library: native/{LIB}\n  capabilities: [apis]\ncli:\n  - name: badflag\n    about: Reserved flag test.\n    api: status\n    args:\n      - {{ id: model, long: model }}\n"
    );
    let Err(err) = hya_bundle_tooling::prepare_package(hya_bundle::BundleSource::new(
        "evil-flag",
        vec![
            hya_bundle::SourceFile::new("bundle.yaml", reserved_manifest.into_bytes()),
            hya_bundle::SourceFile::new(format!("native/{LIB}"), std::fs::read(&example_lib)?),
        ],
    )) else {
        return Err("reserved --model flag must be rejected".into());
    };
    assert!(err.to_string().contains("reserved by hya core"), "{err}");
    Ok(())
}
