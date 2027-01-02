//! What one unattended `exec` run prints, and what it applies to a resumed session.

use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::{
    ForegroundServer, Scratch, TestResult, assert_success, run_bounded, serve_mock_llm,
};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

struct Runs {
    s: Scratch,
    requests: mpsc::Receiver<Value>,
}

/// One provider chunk with `text`.
fn say(text: &str) -> String {
    let chunk = json!({"choices": [{"delta": {"content": text}, "finish_reason": "stop"}]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// One provider answer that announces `text` and calls `tool`.
fn call(text: &str, tool: &str, args: &Value) -> String {
    let chunk = json!({"choices": [{
        "delta": {"content": text, "tool_calls": [{"index": 0, "id": "c1", "type": "function",
            "function": {"name": tool, "arguments": args.to_string()}}]},
        "finish_reason": "tool_calls",
    }]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// The content of the last message `role` sent in `request`.
fn last(request: &Value, role: &str) -> String {
    request["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == role)
        .map(|m| match &m["content"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .next_back()
        .unwrap_or_default()
}

impl Runs {
    /// `reply` answers a chat request; the runs work in `work` with models `stub/one` and `stub/two`.
    fn new(prefix: &str, reply: impl Fn(&Value) -> String + Clone + Send + 'static) -> Res<Self> {
        let s = Scratch::new(prefix)?;
        std::fs::create_dir_all(s.0.join("work"))?;
        std::fs::create_dir_all(s.0.join("state"))?;
        let lis = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/v1", lis.local_addr()?);
        let (tx, requests) = mpsc::channel();
        serve_mock_llm(lis, move |body| {
            let request: Value = serde_json::from_str(&body).unwrap_or_default();
            let answer = reply(&request);
            // The server also asks for the model list, without a body and at any time.
            if !request.is_null() {
                let _ = tx.send(request);
            }
            answer
        });
        let cfg = s.0.join("config/hya");
        std::fs::create_dir_all(&cfg)?;
        std::fs::write(
            cfg.join("config.toml"),
            "schema_version = 3\ndefault_model = \"stub/one\"\n",
        )?;
        std::fs::write(
            cfg.join("models.toml"),
            format!(
                "schema_version = 1\n\n[providers.stub]\nkind = \"openai-completion\"\nbase_url = \"{url}\"\napi_key = \"test\"\nmodels = [\"one\", \"two\"]\n"
            ),
        )?;
        Ok(Self { s, requests })
    }
    fn hya(&self) -> Command {
        let mut cmd = self.s.hya();
        cmd.current_dir(self.s.0.join("work"));
        cmd.arg("--db").arg(self.s.db());
        cmd
    }
    fn run(&self, args: &[&str]) -> Res<Output> {
        let out = run_bounded(self.hya().args(args), Duration::from_secs(60))?;
        assert_success(&args.join(" "), &out);
        Ok(out)
    }
    fn stdout(&self, args: &[&str]) -> Res<String> {
        Ok(String::from_utf8(self.run(args)?.stdout)?)
    }
    fn models(&self) -> Vec<String> {
        self.requests
            .try_iter()
            .filter_map(|r| r["model"].as_str().map(str::to_owned))
            .collect()
    }
    fn server(&self) -> Res<ForegroundServer> {
        let mut cmd = self.s.hya();
        cmd.current_dir(self.s.0.join("work"))
            .args(["server", "run", "--bind", "127.0.0.1:0", "--db"])
            .arg(self.s.db());
        let disc = std::path::PathBuf::from(format!("{}.server.json", self.s.db().display()));
        ForegroundServer::start(cmd, "hya server listening on ", Some(&disc))
    }
}

fn events(jsonl: &str) -> Res<Vec<Value>> {
    Ok(jsonl
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

/// The Session id the run's events carry.
fn session(jsonl: &str) -> Res<String> {
    events(jsonl)?
        .iter()
        .find_map(|e| e["event"]["session"].as_str().map(str::to_owned))
        .ok_or_else(|| "no event names a Session".into())
}

#[test]
fn a_resumed_run_uses_and_keeps_the_requested_model() -> TestResult {
    let r = Runs::new("hya-exec-model", |_| say("fine"))?;
    r.run(&["exec", "first"])?;
    assert!(r.models().iter().all(|m| m == "one"));

    let check = |mode: &str, next: &str| -> TestResult {
        r.run(&["-m", &format!("stub/{next}"), "exec", "-c", "switch"])?;
        let used = r.models();
        assert!(
            !used.is_empty() && used.iter().all(|m| m == next),
            "{mode}: {used:?}"
        );
        r.run(&["exec", "-c", "again"])?;
        let kept = r.models();
        assert!(
            !kept.is_empty() && kept.iter().all(|m| m == next),
            "{mode} later: {kept:?}"
        );
        // A typo must not stay in the session.
        let typo = run_bounded(
            r.hya().args(["-m", "stub/typo", "exec", "-c", "no"]),
            Duration::from_secs(60),
        )?;
        let err = String::from_utf8(typo.stderr)?;
        assert!(
            !typo.status.success() && err.contains("stub/typo"),
            "{mode}: {err}"
        );
        r.run(&["exec", "-c", "still"])?;
        assert!(r.models().iter().all(|m| m == next), "{mode} after a typo");
        Ok(())
    };
    check("direct", "two")?;
    let _server = r.server()?;
    check("routed", "one")?;
    // Roles are the config of the process that runs the session.
    let role = run_bounded(
        r.hya().args(["-m", "@fast", "exec", "-c", "no"]),
        Duration::from_secs(60),
    )?;
    let err = String::from_utf8(role.stderr)?;
    assert!(!role.status.success() && err.contains("@role"), "{err}");
    assert!(r.models().is_empty());
    Ok(())
}

#[test]
fn text_output_is_the_reply_of_this_run_only() -> TestResult {
    let r = Runs::new("hya-exec-text", |req| {
        if last(req, "user").contains("second question") {
            return say("SECOND ANSWER");
        }
        let ran = req["messages"]
            .as_array()
            .is_some_and(|m| m.iter().any(|m| m["role"] == "tool"));
        if ran {
            say("FIRST ANSWER")
        } else {
            call("Looking.", "bash", &json!({"command": "echo tool-output"}))
        }
    })?;
    let first = r.stdout(&["--yolo", "exec", "first question"])?;
    assert_eq!(first, "Looking.\nFIRST ANSWER\n");

    // No tool runs in the later runs, so the engine asks once more and the model repeats itself.
    let again = "SECOND ANSWER\nSECOND ANSWER\n";
    assert_eq!(r.stdout(&["exec", "-c", "second question"])?, again);
    let _server = r.server()?;
    let routed = r.stdout(&["exec", "-c", "second question"])?;
    assert!(
        ["SECOND ANSWER\n", again].contains(&routed.as_str()),
        "{routed:?}"
    );
    Ok(())
}

#[test]
fn json_output_of_a_resumed_run_starts_at_its_own_events() -> TestResult {
    let r = Runs::new("hya-exec-json", |_| say("fine"))?;
    let first = r.stdout(&["exec", "--json", "first question"])?;
    let id = session(&first)?;
    let tail =
        |out: &str| events(out).map(|e| e.last().and_then(|e| e["seq"].as_u64()).unwrap_or(0));
    let mut end = tail(&first)?;
    let mut check = |args: &[&str]| -> TestResult {
        let out = r.stdout(args)?;
        assert!(
            !out.contains("first question") && out.contains("second question"),
            "{args:?}: {out}"
        );
        let events = events(&out)?;
        assert_eq!(session(&out)?, id);
        assert!(
            events.iter().all(|e| e["seq"].as_u64() > Some(end)),
            "{args:?}: {out}"
        );
        // Nothing the run committed is missing.
        let log = r.stdout(&["session", "events", &id])?;
        let stored: Vec<u64> = self::events(&log)?
            .iter()
            .filter_map(|e| e["seq"].as_u64())
            .filter(|s| *s > end)
            .collect();
        let printed: Vec<u64> = events.iter().filter_map(|e| e["seq"].as_u64()).collect();
        assert_eq!(printed, stored, "{args:?}");
        end = tail(&out)?;
        Ok(())
    };
    check(&["exec", "-c", "--json", "second question"])?;
    check(&[
        "exec",
        "-c",
        "--json",
        "--include-subagents",
        "second question",
    ])?;
    let _server = r.server()?;
    check(&["exec", "-c", "--json", "second question"])
}

#[test]
fn a_run_that_declines_a_tool_says_which_flag_allows_it() -> TestResult {
    let r = Runs::new("hya-exec-declined", |req| {
        let msgs = req["messages"].as_array().cloned().unwrap_or_default();
        let since = msgs.iter().rposition(|m| m["role"] == "user").unwrap_or(0);
        if msgs[since..].iter().any(|m| m["role"] == "tool") {
            return say("done");
        }
        call("", "write", &json!({"path": "b.txt", "content": "2"}))
    })?;
    let fresh = r.run(&["exec", "create it"])?;
    assert_eq!(String::from_utf8(fresh.stderr)?, "");
    let file = r.s.0.join("work/b.txt");
    assert!(file.is_file());
    std::fs::remove_file(&file)?;

    let declined = r.run(&["exec", "-c", "create it"])?;
    let err = String::from_utf8(declined.stderr)?;
    assert!(!file.exists());
    assert_eq!(err.matches("hya: declined").count(), 1, "{err}");
    assert!(
        err.contains("--yolo") && err.contains("--permission-mode"),
        "{err}"
    );

    let allowed = r.run(&["--yolo", "exec", "-c", "create it"])?;
    assert_eq!(String::from_utf8(allowed.stderr)?, "");
    assert!(file.is_file());
    std::fs::remove_file(&file)?;

    // A server refuses --yolo on an existing Session, so the notice must not name it.
    let _server = r.server()?;
    let routed = r.run(&["exec", "-c", "--permission-mode", "default", "create it"])?;
    let err = String::from_utf8(routed.stderr)?;
    assert!(!file.exists());
    assert!(
        err.contains("hya: declined") && err.contains("--permission-mode"),
        "{err}"
    );
    assert!(!err.contains("--yolo"), "{err}");
    r.run(&[
        "exec",
        "-c",
        "--permission-mode",
        "accept_edits",
        "create it",
    ])?;
    assert!(file.is_file());
    Ok(())
}

#[test]
fn a_known_slash_command_is_expanded_and_other_text_is_not() -> TestResult {
    let r = Runs::new("hya-exec-command", |_| say("fine"))?;
    let dir = r.s.0.join("config/hya/commands");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("greet.md"),
        "---\ndescription: Greet\n---\nGreet $1 politely.\n",
    )?;
    let sent = |args: &[&str]| -> Res<String> {
        r.requests.try_iter().for_each(drop);
        r.run(args)?;
        Ok(last(&r.requests.try_recv()?, "user"))
    };
    let check = |mode: &str| -> TestResult {
        let expanded = sent(&["exec", "/greet Ada"])?;
        assert!(
            expanded.contains("Greet Ada politely.") && !expanded.contains("/greet"),
            "{mode}: {expanded}"
        );
        for text in [
            "/etc/hosts  explains\nwhat?",
            "/unknown Ada",
            "/compact now",
        ] {
            let literal = sent(&["exec", text])?;
            assert!(literal.contains(text), "{mode}: {literal}");
        }
        Ok(())
    };
    check("direct")?;
    let _server = r.server()?;
    check("routed")
}

/// An MCP server with one tool. It appends the directory it starts in to `argv[1]`
/// and its process ID to `argv[1].pids`.
const MCP: &str = r#"
import json, os, sys
with open(sys.argv[1], "a") as started:
    started.write(os.getcwd() + "\n")
with open(sys.argv[1] + ".pids", "a") as pids:
    pids.write(f"{os.getpid()}\n")
for line in sys.stdin:
    call = json.loads(line)
    if "id" not in call:
        continue
    if call["method"] == "initialize":
        result = {"protocolVersion": call["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "p", "version": "1"}}
    elif call["method"] == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]}
    else:
        result = {"resources": []}
    print(json.dumps({"jsonrpc": "2.0", "id": call["id"], "result": result}), flush=True)
"#;

#[test]
fn the_config_of_a_trusted_project_applies_to_its_own_runs_only() -> TestResult {
    let r = Runs::new("hya-exec-project", |_| say("fine"))?;
    let root = r.s.0.canonicalize()?;
    let script = root.join("mcp.py");
    std::fs::write(&script, MCP)?;
    let started = |name: &str| root.join(format!("started-{name}"));
    let server = |name: &str| {
        format!(
            "[mcp.{name}]\ncommand = [{}, {script:?}, {:?}]\nexposure = \"direct\"\n",
            crate::common::python_manifest_prefix(),
            started(name)
        )
    };
    let user = root.join("config/hya/config.toml");
    let config = std::fs::read_to_string(&user)?;
    std::fs::write(&user, format!("{config}{}", server("user")))?;

    let own = |name: &str| {
        format!(
            "default_model = \"stub/two\"\nreasoning = \"high\"\n{}[mcp.user]\nenabled = false\n",
            server(name)
        )
    };
    for (name, config, trust) in [
        ("alpha", own("alpha"), Some("all")),
        ("beta", server("beta"), Some("all")),
        ("gamma", own("gamma"), Some("limited")),
        ("delta", own("delta"), None),
    ] {
        let dir = root.join("work").join(name);
        std::fs::create_dir_all(dir.join(".hya"))?;
        std::fs::write(dir.join(".hya/config.toml"), config)?;
        if let Some(trust) = trust {
            let dir = dir.to_string_lossy();
            let out = r.s.hya().args(["trust", "set", trust, &dir]).output()?;
            assert_success("trust", &out);
        }
    }
    // The model, MCP tools and stderr of one run in the project `name`.
    let run = |name: &str, flags: &[&str]| -> Res<(String, Vec<String>, String)> {
        r.requests.try_iter().for_each(drop);
        let mut cmd = r.hya();
        cmd.current_dir(root.join("work").join(name));
        let out = run_bounded(
            cmd.args(flags).args(["exec", "hello"]),
            Duration::from_secs(60),
        )?;
        assert_success(name, &out);
        let request = r.requests.try_recv()?;
        let tools = request["tools"].as_array().into_iter().flatten();
        let names = tools.filter_map(|t| t["function"]["name"].as_str());
        let mut mcp: Vec<_> = names
            .filter_map(|n| n.strip_prefix("mcp__")?.strip_suffix("__echo"))
            .map(str::to_owned)
            .collect();
        mcp.sort_unstable();
        let model = request["model"].as_str().unwrap_or_default().to_owned();
        Ok((model, mcp, String::from_utf8(out.stderr)?))
    };
    let check = |mode: &str| -> TestResult {
        // A server of the user can connect after `hya server` starts to answer.
        let mut tries = 0;
        let beta = loop {
            let got = run("beta", &[])?;
            tries += 1;
            if got.1.len() > 1 || tries == 20 {
                break got;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(beta.0, "one", "{mode}");
        assert_eq!(beta.1, ["beta", "user"], "{mode}");
        let alpha = run("alpha", &[])?;
        assert_eq!(alpha.0, "two", "{mode}");
        assert_eq!(alpha.1, ["alpha"], "{mode}");
        let chosen = run("alpha", &["-m", "stub/one"])?;
        assert_eq!(chosen.0, "one", "{mode}");
        for name in ["gamma", "delta"] {
            let (model, tools, err) = run(name, &[])?;
            assert_eq!(model, "one", "{mode} {name}");
            assert_eq!(tools, ["user"], "{mode} {name}");
            assert!(!started(name).exists(), "{mode}: {name} started its server");
            assert!(!err.contains("project config"), "{mode} {name}: {err}");
        }
        Ok(())
    };
    check("direct")?;
    let (_, _, err) = run("alpha", &[])?;
    assert!(
        err.contains("`reasoning`") && err.lines().count() == 1,
        "{err}"
    );
    let dir = root.join("work/alpha");
    let starts = std::fs::read_to_string(started("alpha"))?;
    assert!(
        starts.lines().all(|cwd| std::path::Path::new(cwd) == dir),
        "{starts}"
    );

    std::fs::remove_file(started("alpha"))?;
    let _server = r.server()?;
    check("routed")?;
    // The sessions of the project share one process, until the trust ends.
    let starts = || std::fs::read_to_string(started("alpha"));
    assert_eq!(starts()?.lines().count(), 1);
    let limit =
        r.s.hya()
            .args(["trust", "set", "limited"])
            .arg(&dir)
            .output()?;
    assert_success("trust", &limit);
    let (model, tools, _) = run("alpha", &[])?;
    assert_eq!(
        (model.as_str(), &tools[..]),
        ("one", &["user".to_owned()][..])
    );
    assert_eq!(starts()?.lines().count(), 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_silent_or_dead_project_mcp_server_does_not_break_a_daemon() -> TestResult {
    let r = Runs::new("hya-exec-project-mcp", |_| say("fine"))?;
    let root = r.s.0.canonicalize()?;
    let (script, log) = (root.join("mcp.py"), root.join("started"));
    std::fs::write(&script, MCP)?;
    std::fs::create_dir_all(root.join("work/.hya"))?;
    std::fs::write(
        root.join("work/.hya/config.toml"),
        format!(
            "[mcp.good]\ncommand = [{}, {script:?}, {log:?}]\nexposure = \"direct\"\n[mcp.slow]\ncommand = [\"sleep\", \"600\"]\n",
            crate::common::python_manifest_prefix()
        ),
    )?;
    let trust = ["trust", "set", "all"];
    let out = r.s.hya().args(trust).arg(root.join("work")).output()?;
    assert_success("trust", &out);

    let server = r.server()?;
    let offers_good = || {
        r.requests.try_iter().last().is_some_and(|request| {
            let tools = request["tools"].as_array().into_iter().flatten();
            tools
                .filter_map(|t| t["function"]["name"].as_str())
                .any(|n| n == "mcp__good__echo")
        })
    };
    r.run(&["exec", "first"])?;
    assert!(offers_good());
    let begun = std::time::Instant::now();
    r.run(&["exec", "second"])?;
    assert!(offers_good() && begun.elapsed() < Duration::from_secs(9));

    // A turn starts a server that exited again.
    let pids = std::fs::read_to_string(root.join("started.pids"))?;
    assert_eq!(pids.lines().count(), 1);
    assert_success("kill", &Command::new("kill").arg(pids.trim()).output()?);
    std::thread::sleep(Duration::from_millis(500));
    r.run(&["exec", "third"])?;
    assert!(offers_good());
    assert_eq!(std::fs::read_to_string(&log)?.lines().count(), 2);

    // Reading the sessions of a project starts nothing.
    drop(server);
    std::fs::remove_file(&log)?;
    let server = r.server()?;
    let list = reqwest::get(format!("{}/v2/sessions", server.url)).await?;
    let list: Value = list.error_for_status()?.json().await?;
    assert_eq!(list["sessions"].as_array().map(Vec::len), Some(3));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!log.exists());
    Ok(())
}
