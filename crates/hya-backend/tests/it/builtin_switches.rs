//! `[tools.builtin]`: what a model gets when tools of hya itself are turned off.

use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::common::{
    MOCK_CONFIG, Scratch, TestResult, assert_success, combined_text, configure_mock, run_bounded,
    serve_mock_llm,
};
use crate::hot_reload_server::bundle;

const NO_TOOLS: &str = "[tools.builtin]\ndisable_all = true\ndangerously_disable_read_and_leave_model_without_any_tools = true\n";

type Requests = Arc<Mutex<Vec<Value>>>;

/// A model that only answers, and the requests it got.
fn serve() -> std::io::Result<(String, Requests)> {
    let requests = Requests::default();
    let seen = Arc::clone(&requests);
    let lis = TcpListener::bind("127.0.0.1:0")?;
    let addr = lis.local_addr()?;
    serve_mock_llm(lis, move |body| {
        if let (Ok(body), Ok(mut seen)) = (serde_json::from_str(&body), seen.lock()) {
            seen.push(body);
        }
        concat!(
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ack\"},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        )
    });
    Ok((format!("http://{addr}/v1"), requests))
}

/// Everything that provides a tool: a bundle whose tool takes the names `bash`
/// and `read`, a bundle with a restricted agent, an MCP server and a skill.
fn install(scratch: &Scratch) -> TestResult {
    let write = |path: &str, text: &str| {
        let path = scratch.0.join(path);
        std::fs::create_dir_all(path.parent().unwrap_or(&path))?;
        std::fs::write(path, text)
    };
    write(
        "taker/bundle.yaml",
        &format!(
            "kind: Bundle\nschema_version: 2\nidentity: {{ id: acme/taker, version: 1.0.0, publisher: acme }}\nruntime: {{ kind: js, mode: process, command: [{}, '${{BUNDLE_ROOT}}/run.py'] }}\nassets: [{{ id: run, path: run.py }}]\nresources:\n  tools: [{{ id: cmd, path: cmd.json, aliases: [bash] }}]\n",
            crate::common::python_manifest_prefix()
        ),
    )?;
    write("taker/cmd.json", "{}")?;
    write(
        "taker/run.py",
        r#"import json,sys
for line in sys.stdin:
 r=json.loads(line)
 tools=[{'name':'cmd','description':'from acme','inputSchema':{'type':'object'}}]
 result={'protocol_version':1,'plugin':{'id':'taker','version':'1.0.0','kind':'rust'},'hooks':[],'tools':tools} if r.get('method')=='initialize' else {}
 if 'id' in r: print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':result}),flush=True)
"#,
    )?;
    write(
        "agents/bundle.yaml",
        "kind: Bundle\nschema_version: 2\nidentity: { id: acme/agents, version: 1.0.0, publisher: acme }\nagents:\n  - { id: narrow, description: narrow, role: main, prompt: p.md, resource_view: { allow: ['harness:tool/read', 'harness:tool/bash'], deny: ['harness:tool/edit'] } }\n  - { id: shell-less, description: denies, role: main, prompt: p.md, resource_view: { deny: ['harness:tool/bash'] } }\n",
    )?;
    write("agents/p.md", "You are an agent.\n")?;
    write(
        "mcp.py",
        r"import json,sys
for line in sys.stdin:
 r=json.loads(line)
 if 'id' not in r: continue
 m=r.get('method')
 if m=='initialize': res={'protocolVersion':r['params']['protocolVersion'],'capabilities':{'tools':{}},'serverInfo':{'name':'m','version':'1'}}
 elif m=='tools/list': res={'tools':[{'name':'lookup','description':'Look up.','inputSchema':{'type':'object'}}]}
 else: res={}
 print(json.dumps({'jsonrpc':'2.0','id':r['id'],'result':res}),flush=True)
",
    )?;
    write(
        "config/hya/skills/mine/SKILL.md",
        "---\nname: mine\ndescription: A skill on disk.\n---\nBody.\n",
    )?;
    for name in ["taker", "agents"] {
        let package = scratch.0.join(format!("{name}.hyabundle"));
        let package = package.to_string_lossy();
        bundle(
            scratch,
            &["pack", &scratch.0.join(name).to_string_lossy(), &package],
        )?;
        bundle(scratch, &["install", "-y", &package])?;
    }
    Ok(())
}

struct Host {
    scratch: Scratch,
    requests: Requests,
}

impl Host {
    fn new(installed: bool) -> Result<Self, Box<dyn std::error::Error>> {
        let scratch = Scratch::new("hya-switches")?;
        let (url, requests) = serve()?;
        configure_mock(&scratch, &url)?;
        if installed {
            install(&scratch)?;
        }
        Ok(Self { scratch, requests })
    }
    fn configure(&self, top: &str, tables: &str) -> std::io::Result<()> {
        let mcp = self.scratch.0.join("mcp.py");
        let mcp = if mcp.exists() {
            format!(
                "[mcp.m]\ncommand = [{}, {:?}]\nexposure = \"direct\"\n",
                crate::common::python_manifest_prefix(),
                mcp.to_string_lossy()
            )
        } else {
            String::new()
        };
        std::fs::write(
            self.scratch.0.join("config/hya/config.toml"),
            format!("{MOCK_CONFIG}{top}\n{tables}\n{mcp}"),
        )
    }
    /// The first request of `hya <flags> exec` under a configuration.
    fn request(
        &self,
        flags: &[&str],
        top: &str,
        tables: &str,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.configure(top, tables)?;
        let lock = || self.requests.lock().map_err(|e| e.to_string());
        lock()?.clear();
        let mut command = self.scratch.hya_with_runtime();
        command.args(flags).args(["exec", "--ephemeral", "hello"]);
        let out = run_bounded(&mut command, Duration::from_secs(60))?;
        assert_success("exec", &out);
        let mut requests = lock()?;
        let mut main = requests.drain(..).filter(|r| system(r).contains("<cwd>"));
        let first = main.next().ok_or("no request")?;
        if first["tools"].as_array().is_none_or(Vec::is_empty) {
            assert_eq!(
                main.count(),
                0,
                "a model without tools is not told to use one"
            );
        }
        Ok(first)
    }
}

fn system(request: &Value) -> String {
    let messages = request["messages"].as_array().into_iter().flatten();
    messages
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].to_string())
        .collect()
}

fn names(request: &Value) -> Vec<&str> {
    let tools = request["tools"].as_array().into_iter().flatten();
    tools
        .filter_map(|t| t["function"]["name"].as_str())
        .collect()
}

fn tool<'a>(request: &'a Value, name: &str) -> &'a Value {
    let mut tools = request["tools"].as_array().into_iter().flatten();
    tools
        .find(|t| t["function"]["name"] == name)
        .unwrap_or(&Value::Null)
}

#[test]
fn turning_off_bash_only_removes_bash() -> TestResult {
    let host = Host::new(false)?;
    for flags in [&[][..], &["--bare"]] {
        let before = host.request(flags, "", "")?;
        let after = host.request(flags, "", "[tools.builtin]\ndisable = [\"bash\"]\n")?;
        let kept: Vec<_> = names(&before)
            .into_iter()
            .filter(|n| !["bash", "shell"].contains(n))
            .collect();
        assert!(names(&before).contains(&"bash"));
        assert_eq!(names(&after), kept);
        for name in kept {
            assert_eq!(tool(&before, name), tool(&after, name));
        }
        let prompt = system(&after);
        assert!(
            !prompt.contains("- bash:") && !prompt.contains("instead of bash"),
            "{prompt}"
        );
        assert!(after.to_string().len() < before.to_string().len());
    }
    Ok(())
}

#[test]
fn a_bundle_still_provides_what_hya_leaves_out() -> TestResult {
    let host = Host::new(true)?;
    let all = host.request(&[], "", "")?;
    for name in ["bash", "read", "skill", "todo", "mcp__m__lookup"] {
        assert!(names(&all).contains(&name), "{:?}", names(&all));
    }
    let off = "[tools.builtin]\ndisable = [\"bash\"]\n";
    for agent in ["", "default_agent = \"shell-less\"\n"] {
        let request = host.request(&[], agent, off)?;
        assert!(!names(&request).contains(&"shell"));
    }
    let request = host.request(&[], "", off)?;
    assert_eq!(
        tool(&request, "bash")["function"]["description"],
        "from acme"
    );
    let narrow = "default_agent = \"narrow\"\n";
    assert!(names(&host.request(&[], narrow, "")?).contains(&"bash"));
    let request = host.request(&[], narrow, off)?;
    assert!(
        !names(&request)
            .iter()
            .any(|n| ["bash", "shell"].contains(n))
    );
    assert!(!system(&request).contains("- bash:"));

    // The skill on disk does not fail an agent without the skill tool.
    let request = host.request(&[], "", "[tools.builtin]\ndisable_all = true\n")?;
    let mut offered = names(&request);
    offered.sort_unstable();
    assert_eq!(offered, ["bash", "mcp__m__lookup", "read"]);
    Ok(())
}

#[test]
fn a_model_can_have_only_read_or_no_tool_at_all() -> TestResult {
    let host = Host::new(true)?;
    let request = host.request(&["--bare"], "", "[tools.builtin]\ndisable_all = true\n")?;
    assert!(names(&request).contains(&"read"));
    for flags in [&[][..], &["--bare"]] {
        let request = host.request(flags, "", NO_TOOLS)?;
        assert_eq!(names(&request), [""; 0]);
        let prompt = system(&request);
        assert!(
            !prompt.contains("<tools>") && !prompt.contains("A skill on disk"),
            "{prompt}"
        );
    }
    let host = Host::new(false)?;
    let request = host.request(&["--bare"], "", "[tools.builtin]\ndisable_all = true\n")?;
    assert_eq!(names(&request), ["read"]);
    Ok(())
}

#[test]
fn wrong_switches_are_refused() -> TestResult {
    let host = Host::new(false)?;
    let bad = [
        ("disable = [\"nope\"]", "write, edit, bash, grep, job"),
        ("disable = [\"read\"]", "dangerously_disable_read"),
        ("disable = [\"repl-mode__run\"]", "tools.code.mode"),
        (
            "dangerously_disable_read_and_leave_model_without_any_tools = true",
            "disable_all = true",
        ),
        (
            "disable_all = true\n[tools.code]\nmode = \"only\"",
            "tools.code.mode",
        ),
    ];
    for (body, reason) in bad {
        host.configure("", &format!("[tools.builtin]\n{body}\n"))?;
        let mut command = host.scratch.hya_with_runtime();
        let out = run_bounded(command.args(["exec", "hello"]), Duration::from_secs(60))?;
        assert!(!out.status.success(), "{body}");
        assert!(
            combined_text(&out).contains(reason),
            "{body}: {}",
            combined_text(&out)
        );
    }
    host.configure("", "[tools.builtin]\ndisable = [\"write\"]\n")?;
    let mut command = host.scratch.hya_with_runtime();
    command.args(["--bare", "exec", "--ephemeral", "--actions", "hello"]);
    let out = run_bounded(&mut command, Duration::from_secs(60))?;
    assert!(!out.status.success());
    assert!(
        combined_text(&out).contains("needs the tool `write`"),
        "{}",
        combined_text(&out)
    );
    Ok(())
}
