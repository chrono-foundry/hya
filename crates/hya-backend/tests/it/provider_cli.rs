//! Integration tests for `hya provider add|list|logout|remove` and `--refresh`
//! against a local fake model-list endpoint. Pure validation and formatting live
//! in `src/provider_cmd.rs` unit tests.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use serde_json::json;

use crate::common::{Scratch, TestResult, assert_success, combined_text, create_db};

struct FakeModels {
    base: String,
    fetches: Arc<AtomicUsize>,
    models: Arc<Mutex<Vec<&'static str>>>,
    failures: Arc<Mutex<Vec<StatusCode>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for FakeModels {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl FakeModels {
    async fn start(key: &'static str) -> Result<Self, Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        let fetches = Arc::new(AtomicUsize::new(0));
        let models = Arc::new(Mutex::new(vec!["alpha", "beta"]));
        let failures = Arc::new(Mutex::new(Vec::new()));
        let pending = Arc::clone(&failures);
        let (f, m) = (Arc::clone(&fetches), Arc::clone(&models));
        let app = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move |h: HeaderMap| {
                let (f, m) = (Arc::clone(&f), Arc::clone(&m));
                let pending = Arc::clone(&pending);
                async move {
                    f.fetch_add(1, Ordering::SeqCst);
                    if let Some(status) = pending
                        .lock()
                        .ok()
                        .and_then(|mut responses| responses.pop())
                    {
                        return (status, axum::Json(json!({"error": {"message": "fixture"}})));
                    }
                    let hdr = |k| h.get(k).and_then(|v| v.to_str().ok()).unwrap_or("");
                    if hdr("authorization") == format!("Bearer {key}") || hdr("x-api-key") == key {
                        let data: Vec<_> = m
                            .lock()
                            .map(|ids| {
                                ids.iter()
                                    .map(|id| json!({"id": id, "type": "model"}))
                                    .collect()
                            })
                            .unwrap_or_default();
                        (
                            StatusCode::OK,
                            axum::Json(json!({"data": data, "has_more": false})),
                        )
                    } else {
                        (
                            StatusCode::UNAUTHORIZED,
                            axum::Json(json!({"error": {"message": "bad key"}})),
                        )
                    }
                }
            }),
        );
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(Self {
            base,
            fetches,
            models,
            failures,
            task,
        })
    }
}

fn hya(s: &Scratch) -> std::process::Command {
    let mut command = s.hya();
    command
        .env("HYA_DISABLE_MODELS_FETCH", "1")
        .env("HYA_DISABLE_LOCAL_DISCOVERY", "1");
    command
}

fn provider(s: &Scratch, args: &[&str], input: &str) -> Result<Output, Box<dyn std::error::Error>> {
    with_input(hya(s).arg("provider"), args, input)
}

fn with_input(
    command: &mut std::process::Command,
    args: &[&str],
    input: &str,
) -> Result<Output, Box<dyn std::error::Error>> {
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(input.as_bytes())?;
    Ok(child.wait_with_output()?)
}

fn config(root: &Path) -> String {
    fs::read_to_string(root.join("config/hya/models.toml")).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_replacement_probes_through_the_saved_proxy() -> TestResult {
    let scratch = Scratch::new("hya-interactive-proxy")?;
    let proxy = FakeModels::start("sk-test").await?;
    let direct = FakeModels::start("sk-test").await?;
    let mut args = vec![
        "add",
        "--base-url",
        &direct.base,
        "--protocol",
        "openai",
        "--api-key",
        "sk-test",
        "--yes",
    ];
    let interactive = args.len();
    args.extend([
        "--name",
        "gw",
        "--proxy",
        proxy.base.trim_end_matches("/v1"),
    ]);
    assert_success("add with proxy", &provider(&scratch, &args, "")?);
    assert_success(
        "interactive replacement",
        &provider(&scratch, &args[..interactive], "gw\n")?,
    );
    assert_eq!(proxy.fetches.load(Ordering::SeqCst), 2);
    assert_eq!(direct.fetches.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_add_reject_list_logout_and_remove_end_to_end() -> TestResult {
    let s = Scratch::new("hya-provider-e2e")?;
    let root = &s.0;
    let srv = FakeModels::start("sk-test").await?;

    let bad = provider(
        &s,
        &[
            "add",
            "--name",
            "bad",
            "--base-url",
            &srv.base,
            "--protocol",
            "openai",
            "--api-key",
            "sk-wrong",
        ],
        "",
    )?;
    assert!(!bad.status.success() && combined_text(&bad).contains("rejected"));
    // An unknown --protocol fails before any prompt.
    let unknown = provider(&s, &["add", "--name", "x", "--protocol", "nope"], "")?;
    assert!(
        !unknown.status.success()
            && combined_text(&unknown).contains("unknown provider kind `nope`"),
        "{}",
        combined_text(&unknown)
    );
    assert!(!config(root).contains("bad:") && !root.join("data/hya/auth.json").exists());

    let add = provider(
        &s,
        &["add"],
        &format!("{}\nopenai\nsk-test\nfake\n", srv.base),
    )?;
    assert_success("provider add", &add);
    let out = combined_text(&add);
    assert!(out.contains("alpha") && out.contains("Saved provider `fake`"));
    let yaml = config(root);
    let key_file = root.join("data/hya/auth.json");
    assert!(out.contains(&key_file.display().to_string()));
    assert!(!root.join("config/hya/auth").exists());
    assert!(!root.join("config/hya/auth.json").exists());
    assert!(
        yaml.contains("[providers.fake]")
            && yaml.contains("kind = \"openai\"")
            && !yaml.contains("sk-test")
            && fs::read_to_string(&key_file)?.contains("sk-test")
    );

    fs::write(
        root.join("config/hya/models.toml"),
        yaml.replace(
            "models = []",
            "models = [{ id = \"alpha\", name = \"Alpha Custom\" }, \"gamma\"]",
        ),
    )?;
    let mut login_child = hya(&s)
        .args(["auth", "login", "orphan", "--api-key-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    login_child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(b"sk-orphan\n")?;
    let login_out = login_child.wait_with_output()?;
    assert_success("auth login orphan", &login_out);

    let listed = String::from_utf8(provider(&s, &["list"], "")?.stdout)?;
    for n in ["fake", "openai", "saved key", "orphan"] {
        assert!(listed.contains(n), "list lacks `{n}`:\n{listed}");
    }
    let models_listed = String::from_utf8(hya(&s).args(["model", "list"]).output()?.stdout)?;
    for n in ["fake/alpha", "fake/beta", "fake/gamma"] {
        assert!(
            models_listed.contains(n),
            "model list lacks `{n}`:\n{models_listed}"
        );
    }

    let auth_list = hya(&s).args(["auth", "list", "--json"]).output()?;
    assert_success("auth list", &auth_list);
    let rows: serde_json::Value = serde_json::from_slice(&auth_list.stdout)?;
    let api_account = serde_json::json!({
        "id": 1, "label": null, "base_url": null, "active": true, "signed_in": true, "credential": "api", "oauth_type": null,
        "account_id": null, "email": null, "expires_at": null, "expired": false,
    });
    assert_eq!(
        rows,
        serde_json::json!([
            {"provider": "fake", "provider_kind": "openai", "config_api_key": false,
             "accounts": [api_account]},
            {"provider": "orphan", "provider_kind": null, "config_api_key": false,
             "accounts": [api_account]},
        ])
    );

    let logout = hya(&s).args(["auth", "logout", "fake"]).output()?;
    assert_success("auth logout", &logout);
    assert!(combined_text(&logout).contains("Logged out `fake` account 1 (api key)."));
    let auth: serde_json::Value = serde_json::from_slice(&fs::read(&key_file)?)?;
    assert!(
        auth.get("fake").is_none()
            && auth["orphan"]["token"] == "sk-orphan"
            && config(root).contains("[providers.fake]")
            && combined_text(&provider(&s, &["list"], "")?).contains("no key")
    );
    let again = hya(&s).args(["auth", "logout", "fake"]).output()?;
    assert!(
        !again.status.success()
            && combined_text(&again).contains("no saved credentials for `fake`; saved: orphan"),
        "{}",
        combined_text(&again)
    );

    // Two OAuth accounts under one provider id: logout needs an account id.
    let oauth = |account: &str| {
        serde_json::json!({
            "type": "oauth", "oauth_type": "chatgpt-plan", "access_token": format!("at-{account}"),
            "refresh_token": "secret-refresh", "expires_at": "2099-01-01T00:00:00Z", "account_id": account,
            "client_id": format!("client-{account}"),
            "id_token": "e30.eyJlbWFpbCI6Im1lQGV4YW1wbGUuaW52YWxpZCJ9.secret-id-token",
        })
    };
    fs::write(
        &key_file,
        serde_json::json!({
            "fake": {"active": 2, "accounts": {"1": oauth("alice"), "2": oauth("bob")}},
        })
        .to_string(),
    )?;
    let listed = String::from_utf8(hya(&s).args(["auth", "list", "fake"]).output()?.stdout)?;
    assert!(
        listed.contains("fake  openai\n    1  oauth chatgpt-plan, me@example.invalid  expires=2099-01-01T00:00:00Z\n  * 2  oauth chatgpt-plan, me@example.invalid"),
        "{listed}"
    );
    let ambiguous = hya(&s).args(["auth", "logout", "fake"]).output()?;
    assert!(
        !ambiguous.status.success()
            && combined_text(&ambiguous).contains(
                "`fake` has 2 accounts; name one: 1 (oauth chatgpt-plan, me@example.invalid), 2 (oauth chatgpt-plan, me@example.invalid)"
            ),
        "{}",
        combined_text(&ambiguous)
    );
    assert!(
        !hya(&s)
            .args(["auth", "use", "fake", "3"])
            .output()?
            .status
            .success()
    );
    assert_success(
        "auth use",
        &hya(&s).args(["auth", "use", "fake", "1"]).output()?,
    );
    let logout = hya(&s)
        .args(["--bare", "--pure", "auth", "logout", "fake", "1"])
        .output()?;
    assert_success("auth logout fake 1", &logout);
    assert!(
        combined_text(&logout)
            .contains("Logged out `fake` account 1 (oauth chatgpt-plan, me@example.invalid).")
            && combined_text(&logout)
                .contains("`fake` now uses account 2 (oauth chatgpt-plan, me@example.invalid)."),
        "{}",
        combined_text(&logout)
    );
    let warning = String::from_utf8(logout.stderr)?;
    assert!(warning.contains(
        "remote revocation could not be attempted because the OAuth flow was unavailable"
    ));
    assert!(warning.contains("ChatGPT Settings"));
    let auth: serde_json::Value = serde_json::from_slice(&fs::read(&key_file)?)?;
    assert_eq!(
        auth["fake"],
        serde_json::json!({"active": 2, "accounts": {"2": oauth("bob")}})
    );
    let registrations_path = key_file.with_file_name("auth-registrations.json");
    let registrations: serde_json::Value = serde_json::from_slice(&fs::read(&registrations_path)?)?;
    assert_eq!(
        registrations["fake"]["1"],
        serde_json::json!({
            "oauth_type": "chatgpt-plan", "client_id": "client-alice",
            "account_id": "alice", "email": "me@example.invalid",
        })
    );
    let status = hya(&s).args(["auth", "list", "fake", "--json"]).output()?;
    assert_success("auth list signed-out account", &status);
    let output = combined_text(&status);
    for secret in ["at-alice", "at-bob", "secret-refresh", "secret-id-token"] {
        assert!(!output.contains(secret) && !warning.contains(secret));
    }
    let status: serde_json::Value = serde_json::from_slice(&status.stdout)?;
    assert_eq!(status[0]["accounts"][0]["signed_in"], false);
    assert_eq!(status[0]["accounts"][0]["active"], false);
    let switch = hya(&s).args(["auth", "use", "fake", "1"]).output()?;
    assert!(!switch.status.success());
    assert!(combined_text(&switch).contains(
        "`fake` account 1 is signed out; run `hya auth login fake --oauth chatgpt-plan --account 1`"
    ));
    let again = hya(&s).args(["auth", "logout", "fake", "1"]).output()?;
    assert!(!again.status.success());
    assert!(combined_text(&again).contains("hya auth logout fake 1 --forget"));
    assert_success(
        "forget signed-out account",
        &hya(&s)
            .args(["auth", "logout", "fake", "1", "--forget"])
            .output()?,
    );
    assert_success(
        "sign out last account",
        &hya(&s)
            .args(["--bare", "--pure", "auth", "logout", "fake"])
            .output()?,
    );
    let auth: serde_json::Value = serde_json::from_slice(&fs::read(&key_file)?)?;
    assert!(auth.get("fake").is_none());
    let registrations: serde_json::Value = serde_json::from_slice(&fs::read(&registrations_path)?)?;
    assert!(registrations["fake"].get("1").is_none());
    assert_eq!(registrations["fake"]["2"]["client_id"], "client-bob");
    assert!(!provider(&s, &["remove", "fake"], "n\n")?.status.success());
    assert_success("remove", &provider(&s, &["remove", "fake"], "y\n")?);
    let registrations: serde_json::Value = serde_json::from_slice(&fs::read(&registrations_path)?)?;
    assert!(registrations.get("fake").is_none());
    assert!(!config(root).contains("[providers.fake]"));
    let missing = provider(&s, &["remove", "fake", "--yes"], "")?;
    assert!(!missing.status.success() && combined_text(&missing).contains("not configured"));
    Ok(())
}

#[test]
fn login_saves_credentials_under_hya_home_data() -> TestResult {
    let s = Scratch::new("hya-login-home")?;
    let hya_home = s.0.join("hya-home");
    let mut login_child = hya(&s)
        .env("HYA_HOME", &hya_home)
        .args(["auth", "login", "example", "--api-key-stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    login_child
        .stdin
        .take()
        .ok_or("stdin")?
        .write_all(b"sk-test\n")?;
    assert_success("auth login", &login_child.wait_with_output()?);
    let path = hya_home.join("data/auth.json");
    let auth: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
    assert_eq!(auth["example"], json!({"type": "api", "token": "sk-test"}));
    assert!(!hya_home.join("config").exists());
    assert!(!s.0.join("config/hya").exists());
    assert!(!s.0.join("data/hya/auth.json").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(fs::metadata(path)?.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(hya_home.join("data"))?.permissions().mode() & 0o777,
            0o700
        );
    }
    Ok(())
}

/// An uninstalled provider kind is unavailable.
#[test]
fn protocol_requires_an_installed_provider_bundle() -> TestResult {
    let s = Scratch::new("hya-provider-bare-protocol")?;
    let dir = s.0.join("config/hya");
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("config.toml"),
        "schema_version = 3\n\n[bundles.builtin]\nprofile = \"bare\"\n",
    )?;
    let out = provider(&s, &["add", "--name", "x", "--protocol", "anthropic"], "")?;
    let text = combined_text(&out);
    assert!(
        !out.status.success() && text.contains("unknown provider kind `anthropic`"),
        "{text}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refresh_updates_the_running_backend() -> TestResult {
    let s = Scratch::new("hya-provider-refresh")?;
    let srv = FakeModels::start("sk-test").await?;
    assert_success(
        "add",
        &provider(
            &s,
            &[
                "add",
                "--name",
                "fake",
                "--base-url",
                &srv.base,
                "--protocol",
                "openai-compatible",
                "--api-key",
                "sk-test",
            ],
            "",
        )?,
    );
    // An alias is saved as its canonical kind label.
    let yaml = config(&s.0);
    assert!(
        yaml.contains("kind = \"openai\"") && !yaml.contains("openai-compatible"),
        "{yaml}"
    );
    let db = s.0.join("s.db");
    create_db(&db)?;
    let db_s = db.to_str().ok_or("db")?;
    let started = hya(&s)
        .args(["server", "start", "--json", "--db", db_s])
        .output()?;
    assert_success("server start", &started);
    let url = serde_json::from_slice::<serde_json::Value>(&started.stdout)?["url"]
        .as_str()
        .ok_or("url")?
        .to_string();
    let http = reqwest::Client::new();
    let fetch = || http.get(format!("{url}/v2/models?providerId=fake")).send();

    let result = async {
        let before = fetch().await?.text().await?;
        assert!(
            before.contains("fake/beta") && !before.contains("fake/gamma"),
            "{before}"
        );
        if let Ok(mut m) = srv.models.lock() {
            *m = vec!["alpha", "beta", "gamma"];
        }
        // The loopback daemon is reached directly, never through a system proxy.
        let dead = format!(
            "http://{}",
            std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?
        );
        let listed = hya(&s)
            .args(["provider", "list", "--refresh", "--db", db_s])
            .env("HTTP_PROXY", &dead)
            .env("ALL_PROXY", &dead)
            .env_remove("NO_PROXY")
            .env_remove("no_proxy")
            .output()?;
        assert!(
            listed.status.success() && srv.fetches.load(Ordering::SeqCst) == 3,
            "{}",
            combined_text(&listed)
        );
        assert!(fetch().await?.text().await?.contains("fake/gamma"));

        if let Ok(mut m) = srv.models.lock() {
            *m = vec!["alpha", "beta", "gamma", "delta"];
        }
        let models = hya(&s)
            .args(["model", "list", "fake", "--refresh", "--db", db_s])
            .output()?;
        assert!(
            models.status.success()
                && combined_text(&models).contains("delta")
                && srv.fetches.load(Ordering::SeqCst) == 4
        );
        assert!(fetch().await?.text().await?.contains("fake/delta"));

        // A successful CLI login also synchronizes the running daemon. Only a
        // temporarily unavailable catalog warrants a second request.
        for (failures, expected, updated) in [
            (vec![StatusCode::SERVICE_UNAVAILABLE], 2, true),
            (vec![StatusCode::SERVICE_UNAVAILABLE; 2], 2, false),
            (vec![StatusCode::REQUEST_TIMEOUT], 2, true),
            (vec![StatusCode::TOO_MANY_REQUESTS], 2, true),
            (vec![StatusCode::UNAUTHORIZED], 1, false),
            (vec![StatusCode::BAD_REQUEST; 2], 1, false),
        ] {
            *srv.failures.lock().map_err(|_| "fixture lock poisoned")? = failures;
            let before = srv.fetches.load(Ordering::SeqCst);
            let out = with_input(
                &mut hya(&s),
                &["auth", "login", "fake", "--api-key-stdin", "--db", db_s],
                "sk-test\n",
            )?;
            assert_success("sync after login", &out);
            assert_eq!(
                srv.fetches.load(Ordering::SeqCst) - before,
                expected,
                "{}",
                combined_text(&out)
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).contains("Updated the running backend"),
                updated
            );
            assert_eq!(
                String::from_utf8_lossy(&out.stderr).contains("could not list the models"),
                !updated
            );
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    }
    .await;
    let _ = hya(&s).args(["server", "stop", "--db", db_s]).output();
    result
}

#[test]
fn guided_login_validates_each_step_and_keeps_existing_providers() -> TestResult {
    let s = Scratch::new("hya-guided-login")?;
    let login = |input| with_input(&mut hya(&s), &["--bare", "--pure", "auth", "login"], input);
    let cancelled = login("1\nopenai\nhttps://api.example.org/v1\n")?;
    assert!(!cancelled.status.success());
    assert!(combined_text(&cancelled).contains("login cancelled"));
    let auth = s.0.join("data/hya/auth.json");
    assert!(!auth.exists() && config(&s.0).is_empty());

    let saved = login(
        "0\nCustom API\ninvalid\n1\nftp://bad\nhttps://api.example.org/v1/\n  \nsk-guided\n",
    )?;
    assert_success("guided login", &saved);
    let text = String::from_utf8(saved.stderr)?;
    let mut steps = text.as_str();
    for marker in [
        "1) Custom API",
        "Protocol:",
        "1) openai",
        "Base URL",
        "invalid base URL",
        "API key (masked)",
        "API key must not be empty",
    ] {
        steps = steps
            .split_once(marker)
            .ok_or_else(|| format!("missing {marker} in {text}"))?
            .1;
    }
    assert!(!text.contains("sk-guided") && !String::from_utf8(saved.stdout)?.contains("sk-guided"));
    let models = config(&s.0);
    assert!(models.contains("[providers.example]"));
    assert!(models.contains(r#"base_url = "https://api.example.org/v1""#));
    assert!(models.contains(r#"kind = "openai""#) && !models.contains("sk-guided"));
    assert!(fs::read_to_string(&auth)?.contains("sk-guided"));

    assert_success(
        "second login",
        &login("1\nopenai\nhttps://example.org/v2\nsk-second\n")?,
    );
    let models = config(&s.0);
    assert!(
        models.contains("[providers.example-2]") && models.contains("https://api.example.org/v1")
    );
    let secrets = fs::read_to_string(auth)?;
    assert!(secrets.contains("sk-guided") && secrets.contains("sk-second"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_with_yes_takes_the_suggested_name() -> TestResult {
    let s = Scratch::new("hya-provider-add-yes")?;
    let srv = FakeModels::start("sk-test").await?;
    let args = |base| {
        let fixed = ["--protocol", "openai", "--api-key", "sk-test", "-y"];
        [["add", "--base-url", base].as_slice(), &fixed].concat()
    };
    for _ in 0..2 {
        let added = provider(&s, &args(&srv.base), "")?;
        assert_success("add -y", &added);
        assert!(combined_text(&added).contains("Saved provider `local`"));
    }
    // The suggestion never replaces a provider at another address.
    let other = FakeModels::start("sk-test").await?;
    let taken = provider(&s, &args(&other.base), "")?;
    assert!(!taken.status.success());
    let text = combined_text(&taken);
    assert!(
        text.contains("`local` already exists") && text.contains("--name"),
        "{text}"
    );
    assert!(config(&s.0).contains(&srv.base));
    // A trailing slash does not make another address.
    let slash = config(&s.0).replace(&srv.base, &format!("{}/", srv.base));
    let path = s.0.join("config/hya/models.toml");
    fs::write(&path, &slash)?;
    assert_success("add -y again", &provider(&s, &args(&srv.base), "")?);
    // Nor does it replace a disabled provider, which would stay unusable.
    let off = slash.replace("[providers.local]", "[providers.local]\nenabled = false");
    fs::write(&path, &off)?;
    let taken = provider(&s, &args(&other.base), "")?;
    assert!(!taken.status.success());
    assert!(combined_text(&taken).contains("disabled"));
    assert_eq!(config(&s.0), off);
    Ok(())
}

#[test]
fn a_saved_key_declares_a_built_in_provider_and_warns_about_others() -> TestResult {
    let s = Scratch::new("hya-login-preset")?;
    let login = |id: &str| {
        let args = ["auth", "login", id, "--api-key-stdin"];
        with_input(&mut hya(&s), &args, "sk-test\n")
    };
    let known = login("openrouter")?;
    assert_success("login openrouter", &known);
    assert!(combined_text(&known).contains("Added provider `openrouter`"));
    let models = config(&s.0);
    assert!(
        models.contains("[providers.openrouter]")
            && models.contains("base_url = \"https://openrouter.ai/api/v1\"")
            && !models.contains("sk-test"),
        "{models}"
    );
    // An entry the user already has stays as it is.
    let custom = models.replace("https://openrouter.ai/api/v1", "http://127.0.0.1:9/v1");
    fs::write(s.0.join("config/hya/models.toml"), &custom)?;
    assert_success("login again", &login("openrouter")?);
    assert_eq!(config(&s.0), custom);
    let listed = String::from_utf8(provider(&s, &["list"], "")?.stdout)?;
    assert!(
        listed.contains("openrouter  openai") && !listed.contains("Saved credentials without"),
        "{listed}"
    );

    let unknown = login("foo")?;
    assert_success("login foo", &unknown);
    let err = String::from_utf8(unknown.stderr)?;
    assert!(
        err.contains("`foo`") && err.contains("not a built-in") && err.contains("provider add"),
        "{err}"
    );
    assert_eq!(config(&s.0), custom);
    let off = custom.replace(
        "[providers.openrouter]",
        "[providers.openrouter]\nenabled = false",
    );
    fs::write(s.0.join("config/hya/models.toml"), &off)?;
    let disabled = login("openrouter")?;
    assert_success("login disabled", &disabled);
    let err = String::from_utf8(disabled.stderr)?;
    assert!(
        err.contains("is disabled") && err.contains("enabled = true"),
        "{err}"
    );
    assert_eq!(config(&s.0), off);
    assert!(!login("hya")?.status.success());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_model_is_a_declared_one_and_is_reported() -> TestResult {
    let s = Scratch::new("hya-model-default")?;
    let srv = FakeModels::start("sk-test").await?;
    let default = |args: &[&str]| -> Result<String, Box<dyn std::error::Error>> {
        let out = hya(&s).args(["model", "default"]).args(args).output()?;
        assert_success("model default", &out);
        Ok(String::from_utf8(out.stdout)?)
    };
    assert_eq!(default(&[])?, "hya/offline\n");
    fs::write(
        s.0.join("config/hya/models.toml"),
        format!(
            "schema_version = 1\n[providers.gw]\nkind = \"openai\"\nbase_url = \"{}\"\napi_key = \"sk-test\"\nmodels = [\"beta\"]\n",
            srv.base
        ),
    )?;
    assert_eq!(default(&[])?, "gw/beta\n");
    // Discovery adds `alpha`, which sorts first but was never declared.
    let list = hya(&s).args(["model", "list", "--refresh"]).output()?;
    assert!(combined_text(&list).contains("gw/alpha"));
    assert_eq!(default(&[])?, "gw/beta\n");
    let report: serde_json::Value = serde_json::from_str(&default(&["--json"])?)?;
    assert_eq!(report["default_model"], "gw/beta", "{report}");
    assert_eq!(report["configured"], "hya/offline", "{report}");

    assert!(default(&["gw/alpha#high"])?.contains("Set default_model"));
    assert_eq!(default(&[])?, "gw/alpha#high\n");
    Ok(())
}
