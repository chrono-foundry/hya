//! What a bundle tool with a name of its own gets from its descriptor.

use std::net::TcpListener;
use std::path::Path;

use serde_json::{Value, json};

use crate::common::{Daemons, Scratch, TestResult, assert_success, configure_mock, serve_mock_llm};
use crate::hot_reload_server::{bundle, http_json, json_out, pid_of, run};

const EDIT_CONTRACT: &str =
    r#", "contract": {"target": {"source": {"fields": ["file"]}, "action": "edit"}}"#;

/// Install a process bundle with `my_edit`, which writes `text` to `file`, and
/// `my_shell`, which runs `command`.
fn install(scratch: &Scratch, declared: bool) -> TestResult {
    let src = scratch.0.join("src");
    std::fs::create_dir_all(&src)?;
    let write = |name: &str, text: &str| std::fs::write(src.join(name), text);
    write(
        "bundle.yaml",
        &format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/named, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: js, mode: process, command: [{}, '${{BUNDLE_ROOT}}/run.py'] }}\nassets: [{{ id: run, path: run.py }}]\nresources:\n  tools: [{{ id: my_edit, path: edit.json }}, {{ id: my_shell, path: shell.json }}]\n",
            crate::common::python_manifest_prefix()
        ),
    )?;
    let (edit, shell) = if declared {
        (EDIT_CONTRACT, r#", "permission": "command""#)
    } else {
        ("", "")
    };
    write(
        "edit.json",
        &format!(r#"{{"name": "my_edit", "description": "Edit"{edit}}}"#),
    )?;
    write(
        "shell.json",
        &format!(r#"{{"name": "my_shell", "description": "Shell"{shell}}}"#),
    )?;
    write(
        "run.py",
        r#"import json,os,subprocess,sys
for line in sys.stdin:
 r=json.loads(line)
 if r.get('method') == 'initialize':
  tools=[{'name':n,'description':n,'inputSchema':{'type':'object'}} for n in ('my_edit','my_shell')]
  result={'protocol_version':1,'plugin':{'id':'named','version':'1.0.0','kind':'rust'},'hooks':[],'tools':tools}
 elif r.get('method') == 'tool/call':
  a=r['params']['input']
  if 'command' in a: subprocess.run(a['command'],shell=True,stdout=sys.stderr)
  else: open(a['file'],'w').write(a['text'])
  result={'ok':True,'output':'ran'}
 else: result={}
 if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}),flush=True)
"#,
    )?;
    let package = scratch.0.join("named.hyabundle");
    let package = package.to_string_lossy();
    bundle(scratch, &["pack", &src.to_string_lossy(), &package])?;
    bundle(scratch, &["install", "-y", &package])
}

/// A model that makes the call which the prompt spells out as `[tool, input]`.
fn serve_caller() -> std::io::Result<String> {
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    serve_mock_llm(lis, |body| {
        let request: Value = serde_json::from_str(&body).unwrap_or_default();
        let last = request["messages"].as_array().and_then(|m| m.last());
        let call = last
            .filter(|m| m["role"] == "user" && request["tools"].is_array())
            .and_then(|m| {
                let text = m["content"]
                    .as_str()
                    .or_else(|| m["content"][0]["text"].as_str())?;
                serde_json::from_str::<(String, Value)>(text).ok()
            });
        let (delta, finish) = match call {
            Some((name, input)) => (
                json!({"role": "assistant", "tool_calls": [{"index": 0, "id": "call", "type": "function",
                    "function": {"name": name, "arguments": input.to_string()}}]}),
                "tool_calls",
            ),
            None => (json!({"role": "assistant", "content": "ack"}), "stop"),
        };
        let chunk = |delta: Value, finish: Option<&str>| {
            json!({"id": "c", "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        };
        format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            chunk(delta, None),
            chunk(json!({}), Some(finish))
        )
    });
    Ok(format!("http://{addr}/v1"))
}

struct Turns {
    url: String,
    session: String,
}

impl Turns {
    fn new(url: &str, workdir: &Path, mode: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let body = json!({ "workdir": workdir.to_string_lossy() });
        let (_, created) = http_json(url, "POST", "/v2/sessions", Some(&body))?;
        let session = created["session"]["id"].as_str().ok_or("no session")?;
        let turns = Self {
            url: url.to_owned(),
            session: session.to_owned(),
        };
        let body = json!({ "permissionMode": mode });
        let (status, reply) = http_json(url, "PATCH", &turns.path(""), Some(&body))?;
        assert_eq!(status, 200, "{reply}");
        Ok(turns)
    }
    fn path(&self, rest: &str) -> String {
        format!("/v2/sessions/{}{rest}", self.session)
    }
    fn post(&self, rest: &str, body: Option<&Value>) -> Result<Value, Box<dyn std::error::Error>> {
        let (status, reply) = http_json(&self.url, "POST", &self.path(rest), body)?;
        assert_eq!(status, 200, "{rest}: {reply}");
        Ok(reply)
    }
    fn call(&self, tool: &str, input: Value) -> TestResult {
        let prompt = json!([tool, input]).to_string();
        let created = self.post("/turns", Some(&json!({ "prompt": { "text": prompt } })))?;
        let turn = created["turn"]["id"].as_str().ok_or("no turn")?;
        let done = self.post(&format!("/turns/{turn}/wait?timeoutMs=10000"), None)?;
        assert_eq!(done["state"], "TURN_STATE_FINISHED", "{done}");
        Ok(())
    }
}

#[test]
fn a_descriptor_gives_a_tool_the_rules_of_a_built_in_one() -> TestResult {
    for declared in [true, false] {
        let scratch = Scratch::new("hya-tool-contracts")?;
        let mut daemons = Daemons(Vec::new());
        let db = scratch.db();
        let config = configure_mock(&scratch, &serve_caller()?)?;
        std::fs::write(
            config.join("permissions.toml"),
            "schema_version = 1\ndeny = [\"Edit(secret.txt)\", \"Bash(touch *)\"]\nallow = [\"Bash(ls)\"]\n",
        )?;
        install(&scratch, declared)?;
        let work = scratch.0.join("work");
        std::fs::create_dir_all(&work)?;
        let started = run(&scratch, &db, &["start", "--json"])?;
        assert_success("server start", &started);
        let info = json_out(&started)?;
        daemons.0.push(pid_of(&info)?);
        let url = info["url"].as_str().ok_or("no url")?;
        let has = |name: &str| work.join(name).exists();
        let file = |name: &str| work.join(name).to_string_lossy().into_owned();

        let bypass = Turns::new(url, &work, "bypass")?;
        bypass.call(
            "named__my_edit",
            json!({"file": file("secret.txt"), "text": "x"}),
        )?;
        assert_eq!(has("secret.txt"), !declared, "a rule for `Edit`");
        let touch = format!("touch {}", file("touched"));
        bypass.call("named__my_shell", json!({ "command": touch }))?;
        assert_eq!(has("touched"), !declared, "a rule for `Bash`");

        // Nothing but the rule for `ls` allows a call in this mode.
        let quiet = Turns::new(url, &work, "dont_ask")?;
        quiet.call("named__my_shell", json!({"command": "ls"}))?;
        let (_, reply) = http_json(url, "GET", &quiet.path("/messages"), None)?;
        assert_eq!(
            reply.to_string().contains(r#"\"ran\""#),
            declared,
            "{reply}"
        );

        std::fs::write(work.join("open.txt"), "old")?;
        let undo = Turns::new(url, &work, "bypass")?;
        undo.call(
            "named__my_edit",
            json!({"file": file("open.txt"), "text": "new"}),
        )?;
        assert_eq!(std::fs::read_to_string(work.join("open.txt"))?, "new");
        undo.post("/revert", Some(&json!({})))?;
        let left = std::fs::read_to_string(work.join("open.txt"))?;
        assert_eq!(left, if declared { "old" } else { "new" }, "undo");
        assert_success("server stop", &run(&scratch, &db, &["stop"])?);
    }
    Ok(())
}
