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
            let _ = tx.send(request);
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
