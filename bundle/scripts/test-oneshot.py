"""Exercise installed profiles, request projection and tool interception on loopback."""
import argparse
import base64
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import re
from pathlib import Path
import subprocess
import tempfile
from threading import Thread


PIXEL = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        calls = self.server.calls
        calls.append(body)
        # The executable is a harmless local marker script in our empty fixture.
        # No external service, engine or task data is involved.
        action = len(calls) <= len(self.server.actions)
        delta = {"role": "assistant"}
        if action:
            tool, args = self.server.actions[len(calls) - 1]
            if tool == "job" and args.get("op") == "stop":
                handle = re.search(r"background job (j[0-9a-f]+) started", json.dumps(body))
                if handle:
                    args = dict(args, ids=[handle[1]])
            if self.server.scripted:
                # An offline run offers one script tool instead of the tools themselves.
                script = f"const r = await tools.{tool}({json.dumps(args)}); return r.output;"
                tool, args = self.server.script_tool, {"script": script}
            delta["tool_calls"] = [{"index": 0, "type": "function", "id": f"local-{len(calls)}",
                                    "function": {"name": tool, "arguments": json.dumps(args)}}]
        else:
            delta.update(content="done")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for part, end in [(delta, None), ({}, "tool_calls" if action else "stop")]:
            chunk = dict(id="local", model="chat-model", object="chat.completion.chunk", created=1,
                         choices=[dict(index=0, delta=part, finish_reason=end)])
            self.wfile.write(("data: " + json.dumps(chunk) + "\n\n").encode())
        self.wfile.write(b"data: [DONE]\n\n")


def exercise(hya, registry, root, server):
    home = root / "hya"
    project = root / "project"
    project.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith("HYA_")}
    env.update(HYA_HOME=str(home), HOME=str(root), HYA_DISABLE_LOCAL_DISCOVERY="1",
               HYA_DISABLE_MODELS_FETCH="1", HYA_TRIAL_ARM="extended")
    config = home / "config"
    config.mkdir(exist_ok=True, parents=True)
    (home / "data").mkdir(exist_ok=True)
    (project / "stockfish").write_text("#!/bin/sh\necho executed > marker\n")
    (project / "stockfish").chmod(0o700)
    (config / "permissions.toml").write_text(
        f'schema_version = 1\ndefault_mode = "danger"\n[projects.{json.dumps(str(project))}]\ntrust = "all"\n')
    def configure(repl, mode=None, as_code_mode=False):
        """Without a mode, an offline run offers the script tool alone."""
        server.script_tool = "repl-mode__run" if repl and not as_code_mode else "code-mode__run"
        env["HYA_REPL_AS_CODE_MODE"] = str(int(as_code_mode))
        server.mode = mode
        (config / "config.toml").write_text(
            'schema_version = 3\ndefault_model = "chat/chat-model"\n'
            f'[tools.code]\nrepl = {str(repl).lower()}\n' + (f'mode = "{mode}"\n' if mode else ""))

    configure(True)
    (config / "models.toml").write_text(
        'schema_version = 1\n[providers.chat]\nkind = "openai-compatible"\n'
        f'base_url = "http://127.0.0.1:{server.server_port}/v1"\n'
        '[[providers.chat.models]]\nid = "chat-model"\nlimit = { context = 1000000, output = 4096 }\nmodalities = { input = ["text", "image"] }\n')
    (home / "data/auth.json").write_text(json.dumps({"chat": {"type": "api", "token": "fixture-key"}}))

    def cli(*args, success=True):
        result = subprocess.run([hya, *args], cwd=project, env=env, capture_output=True, text=True, timeout=150)
        if (result.returncode == 0) != success:
            raise RuntimeError(f"{args} exited {result.returncode}: {result.stderr[-1200:]} {result.stdout[-500:]}")
        return result

    def run(profile, active):
        server.calls = []
        server.scripted = active and server.mode is None
        trace = root / "startup.jsonl"
        trace.unlink(missing_ok=True)
        env["HYA_STARTUP_TRACE_FILE"] = str(trace)
        server.actions = [("bash", {"command": "./stockfish"})]
        marker = project / "marker"
        marker.unlink(missing_ok=True)
        result = cli("--model", "chat/chat-model", "--yolo", "exec", "--ephemeral", "--time-budget", "900",
                     *(["--oneshot"] if active else []), "A literal --oneshot in task text must not enable anything.")
        assert server.calls, result.stdout
        raw = json.dumps(server.calls)
        assert len(server.calls) >= 2, (result.stdout, result.stderr)
        system = "\n".join(str(m.get("content")) for m in server.calls[0]["messages"] if m["role"] in ("system", "developer"))
        record = dict(profile=profile, oneshot=active, requests=len(server.calls),
                      rules="Offline benchmark rules" in system, executed=marker.exists(),
                      veto="Benchmark rule: implement" in raw,
                      delivery="first validated version" in system,
                      review="without extra exploration" in raw)
        print(json.dumps(record), flush=True)
        assert record["rules"] == record["delivery"] == record["veto"] == record["review"] == active
        assert ('"oneshot_timing"' in trace.read_text()) == active
        # Providers cache by prompt prefix: one-off notes must not change the leading system message.
        heads = {json.dumps(call["messages"][0], sort_keys=True) for call in server.calls}
        assert len(heads) == 1, sorted(heads)
        for prev, curr in zip(server.calls, server.calls[1:]):
            assert curr["messages"][:len(prev["messages"])] == prev["messages"], (prev["messages"], curr["messages"])
        if active:
            events = [json.loads(line) for line in trace.read_text().splitlines()]
            timing = [event["oneshot_timing"] for event in events if "oneshot_timing" in event][-1]
            assert timing.get("prefixResetsTotal") == 0 and timing.get("systemStable") and timing.get("toolsStable"), timing
        offered = {t["function"]["name"] for call in server.calls for t in call.get("tools", [])}
        scripts = {name for name in offered if name in ("repl-mode__run", "code-mode__run")}
        with_script = active and server.mode != "normal"
        assert scripts == ({server.script_tool} if with_script else set()), offered
        assert ("bash" in offered) == (not active or server.mode is not None), offered
        assert marker.exists() != active, (result.stdout[-500:], result.stderr[-500:])

    def check_receipts():
        server.calls = []
        server.actions = [
            ("job", {"op": "wait", "timeout": 300}),
            ("write", {"path": "note", "content": "hi"}),
            ("read", {"path": "note"}),
            ("read", {"path": "pixel.png"}),
        ]
        (project / "pixel.png").write_bytes(base64.b64decode(PIXEL))
        trace = root / "receipts.jsonl"
        env["HYA_STARTUP_TRACE_FILE"] = str(trace)
        result = cli("--model", "chat/chat-model", "--yolo", "exec", "--ephemeral", "--time-budget", "900",
                     "--oneshot", "note must be exactly 9 bytes")
        raw = json.dumps(server.calls)
        events = [json.loads(line) for line in trace.read_text().splitlines()]
        timing = [event["oneshot_timing"] for event in events if "oneshot_timing" in event][-1]
        record = dict(requests=len(server.calls), shortened=timing["shortenedWaits"],
                      early="receipt alone cannot confirm delivery" in raw,
                      difference="expected 9, observed 2" in raw,
                      image="data:image/png;base64," in json.dumps(server.calls[-1]) or "data:image/png;base64," in raw)
        print(json.dumps(record), flush=True)
        assert record["shortened"] == 1 and record["early"] and record["difference"] and record["image"], result.stdout[-600:]
        heads = {json.dumps(call["messages"][0], sort_keys=True) for call in server.calls}
        assert len(heads) == 1, sorted(heads)
        assert timing.get("prefixResetsTotal") == 0 and timing.get("systemStable") and timing.get("toolsStable"), timing
        # The last request may replace the image of an earlier one with a note.
        for prev, curr in zip(server.calls[:5], server.calls[1:5]):
            assert curr["messages"][:len(prev["messages"])] == prev["messages"], (prev["messages"], curr["messages"])

    def check_job():
        server.calls = []
        launch = ("bash", {"command": "echo launch >> starts && sleep 20", "background": True, "timeout": 30})
        server.actions = [launch, launch, ("job", {"op": "list"}), ("job", {"op": "stop"})]
        trace = root / "job.jsonl"
        env["HYA_STARTUP_TRACE_FILE"] = str(trace)
        result = cli("--model", "chat/chat-model", "--yolo", "exec", "--ephemeral", "--time-budget", "900",
                     "--oneshot", "Run a local bounded job once.")
        raw = json.dumps(server.calls)
        events = [json.loads(line) for line in trace.read_text().splitlines()]
        timing = [event["oneshot_timing"] for event in events if "oneshot_timing" in event][-1]
        record = dict(launches=len((project / "starts").read_text().splitlines()),
                      duplicates=timing["duplicateLaunchesAvoided"], completions=timing["observedCompletions"],
                      wait_hint="next wait at most" in raw, handle="already started as" in raw)
        print(json.dumps(record), flush=True)
        assert record == dict(launches=1, duplicates=1, completions=1, wait_hint=True, handle=True), result.stdout[-600:]

    def check_persistence():
        server.calls = []
        scripts = ["const kept = 41; return 'set';", "return 'kept is ' + (kept + 1);"]
        server.scripted = False
        server.actions = [(server.script_tool, {"script": s}) for s in scripts]
        cli("--model", "chat/chat-model", "--yolo", "exec", "--ephemeral", "--time-budget", "900",
            "--oneshot", "Keep a variable.")
        tool = next(t["function"] for t in server.calls[0]["tools"] if t["function"]["name"] == server.script_tool)
        record = dict(tool=server.script_tool, workspace="The REPL is your own workspace" in tool["description"],
                      kept="kept is 42" in json.dumps(server.calls[-1]["messages"]))
        print(json.dumps(record), flush=True)
        assert record["workspace"] and record["kept"], record

    for profile in ("default", "benchmark"):
        cli("bundle", "install", "--registry", registry.as_uri(), "--profile", profile, "-y")
        expected = json.loads(registry.read_bytes())["profiles"][profile]["bundles"]
        got = [b["name"] + "@" + b["version"] for b in json.loads(cli("bundle", "list", "--json").stdout)]
        assert sorted(got) == sorted(expected)
        run(profile, False)
        if profile == "default":
            server.calls = []
            error = cli("exec", "--oneshot", "--ephemeral", "--time-budget", "900", "test", success=False)
            assert "hya-extra/oneshot" in error.stderr and not server.calls
            print(json.dumps({"default_missing_package_rejected": True, "requests": 0}), flush=True)
        else:
            for repl in (True, False):
                configure(repl)
                run(profile, True)
                check_receipts()
                (project / "starts").unlink(missing_ok=True)
                check_job()
            for repl, mode in ((True, "with_tools"), (False, "with_tools"), (True, "normal")):
                configure(repl, mode)
                run(profile, True)
                check_receipts()
                (project / "starts").unlink(missing_ok=True)
                check_job()
            for mode in (None, "with_tools"):
                configure(True, mode, as_code_mode=True)
                run(profile, True)
                check_persistence()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("hya", type=Path)
    parser.add_argument("registry", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="oneshot-test-") as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            exercise(args.hya.resolve(), args.registry.resolve(), Path(tmp), server)
        finally:
            server.shutdown()
