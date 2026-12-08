//! `hya acp` over stdio: MCP peers that cannot start in `session/new`.

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::Scratch;
use crate::plugin::mcp::{STREAMABLE_FIXTURE, spawn_fixture};

struct Acp {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
    next: u64,
}

impl Acp {
    fn start(scratch: &Scratch) -> Result<Self, Box<dyn std::error::Error>> {
        let db = scratch.0.join("acp.sqlite");
        let mut child = scratch
            .hya()
            .args(["acp", "--db"])
            .arg(&db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let mut acp = Self {
            child,
            stdin,
            lines,
            next: 0,
        };
        acp.call(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": {"name": "it", "version": "0"}}),
        )?;
        Ok(acp)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, Box<dyn std::error::Error>> {
        self.next += 1;
        let id = self.next;
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{req}")?;
        self.stdin.flush()?;
        loop {
            let line = self.lines.recv_timeout(Duration::from_secs(60))?;
            let msg: Value = serde_json::from_str(&line)?;
            if msg["id"] == id {
                return Ok(msg);
            }
        }
    }

    fn new_session(
        &mut self,
        cwd: &str,
        servers: Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.call("session/new", json!({"cwd": cwd, "mcpServers": servers}))
    }
}

impl Drop for Acp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn closed_port() -> Result<u16, std::io::Error> {
    Ok(std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port())
}

#[test]
fn acp_session_new_reports_mcp_startup_failures() -> crate::common::TestResult {
    let scratch = Scratch::new("hya-acp-mcp-startup")?;
    let work = scratch.0.join("work");
    std::fs::create_dir_all(&work)?;
    let cwd = work.to_str().ok_or("utf-8 workdir")?;
    let mut acp = Acp::start(&scratch)?;

    let ok = acp.new_session(cwd, json!([]))?;
    assert!(ok["result"]["sessionId"].is_string(), "{ok}");

    let port = closed_port()?;
    let http = acp.new_session(
        cwd,
        json!([{
            "type": "http",
            "name": "dead-http",
            "url": format!("http://user:url-pass@127.0.0.1:{port}/mcp?token=url-token"),
            "headers": [{"name": "Authorization", "value": "Bearer header-secret"}],
        }]),
    )?;
    let err = &http["error"];
    assert_eq!(err["code"], -32012, "{http}");
    let msg = err["message"].as_str().unwrap_or_default();
    assert!(
        msg.starts_with("MCP server `dead-http` failed during initialize:"),
        "{http}"
    );
    let raw = http.to_string();
    for secret in ["url-pass", "url-token", "header-secret"] {
        assert!(!raw.contains(secret), "{secret} leaked: {raw}");
    }

    let stdio = acp.new_session(
        cwd,
        json!([{"name": "exits", "command": "/usr/bin/true", "args": [], "env": []}]),
    )?;
    assert_eq!(stdio["error"]["code"], -32012, "{stdio}");
    assert!(
        stdio["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .starts_with("MCP server `exits` failed during initialize:"),
        "{stdio}"
    );

    let relative = acp.new_session(
        cwd,
        json!([{"name": "relative", "command": "true", "args": [], "env": []}]),
    )?;
    assert_eq!(relative["error"]["code"], -32602, "{relative}");

    let (port, _fixture) = spawn_fixture(STREAMABLE_FIXTURE, &[]);
    let healthy = acp.new_session(
        cwd,
        json!([{"type": "http", "name": "healthy", "url": format!("http://127.0.0.1:{port}/mcp"), "headers": []}]),
    )?;
    assert!(healthy["result"]["sessionId"].is_string(), "{healthy}");
    Ok(())
}
