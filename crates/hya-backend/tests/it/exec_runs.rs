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
