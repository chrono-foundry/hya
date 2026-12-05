#!/usr/bin/env python3
"""Install and drive the HT-19.1 profile against the offline load fixture."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime
import functools
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import resource
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import threading
import time
from urllib.parse import urlsplit
from urllib.request import ProxyHandler, build_opener


ROOT = Path(__file__).resolve().parents[1]
ARTIFACT_ROUTE = "/v2/artifacts/"
SOAK_MAX_COMMIT_STALL_SECS = 30
SOAK_WAL_CEILING_BYTES = 256 * 1024 * 1024
SIGNER = """
#[allow(dead_code)]
mod sigstore_fixture;
use std::{env, fs, io, path::PathBuf};
use sigstore_fixture::FixtureSigner;

fn main() -> io::Result<()> {
    let paths: Vec<PathBuf> = env::args_os().skip(1).map(PathBuf::from).collect();
    let signer = FixtureSigner::new();
    fs::write(&paths[0], signer.root())?;
    for pair in paths[2..].chunks_exact(2) {
        let bytes = fs::read(&pair[0])?;
        let proof = if pair[0] == paths[1] {
            signer.sign_advisories(&bytes)
        } else {
            signer.sign_bundle(&bytes)
        };
        fs::write(&pair[1], proof)?;
    }
    Ok(())
}
"""


def read_json(path):
    return json.loads(path.read_text())


def run(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs)


class Registry(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, registry, artifacts, requests, **kwargs):
        self.artifacts = artifacts
        self.requests = requests
        super().__init__(*args, directory=registry, **kwargs)

    def translate_path(self, path):
        route = urlsplit(path).path
        if route.startswith(ARTIFACT_ROUTE):
            filename = route.removeprefix(ARTIFACT_ROUTE)
            if Path(filename).name == filename and filename.endswith(".hyabundle"):
                return str(self.artifacts / filename)
        return super().translate_path(path)

    def log_request(self, code="-", size="-"):
        self.requests.append({"path": self.path, "status": code})


def retired_symbols(path):
    # The source guard also scans this script for active references.
    suffix = rb"_v" + rb"2"
    pattern = re.compile(
        rb"hya_native_(?:abi|register|with_runtime|share_deadline)" + suffix
        + rb"|export_native_bundle" + suffix
    )
    return sorted({match.decode() for match in pattern.findall(path.read_bytes())})


def verify_archives(registry, artifacts, profile, tmp):
    libraries = []
    for pin in profile:
        name, version = pin.rsplit("@", 1)
        bundle = read_json(registry / "v2/bundles" / f"{name}.json")
        release = next(row for row in bundle["versions"] if row["version"] == version)
        if release["runtime_kind"] != "native":
            continue
        archive = next(row for row in release["artifacts"]
                       if row["target"] == "x86_64-unknown-linux-gnu")
        if archive["abi_major"] != 3:
            raise ValueError(f"{pin} declares ABI {archive['abi_major']}")
        library = tmp / "bundle.so"
        with library.open("wb") as stream:
            subprocess.run(
                [shutil.which("7z") or "7zz", "x", "-so", "-r",
                 artifacts / archive["filename"], "*.so"],
                check=True, stdout=stream,
            )
        exports = {line.split()[-1] for line in
                   run("nm", "-D", "--defined-only", library).splitlines() if line}
        retired = retired_symbols(library)
        if "hya_v3_entry" not in exports or retired:
            raise ValueError(f"{pin} failed native symbol verification: {retired}")
        libraries.append({"bundle": name, "version": version, "abi_major": 3,
                          "entry": "hya_v3_entry", "retired_symbols": retired,
                          "archive_sha256": archive["sha256"]})
    return libraries


def sign_registry(registry, archives, scratch, root):
    """Use the host CLI tests' Fulcio/Rekor fixture for an isolated registry."""
    destination = scratch / "registry"
    for directory in (".well-known", "v2"):
        shutil.copytree(registry / directory, destination / directory)
    (destination / "v2/artifacts").mkdir(exist_ok=True)
    signer = scratch / "signer"
    (signer / "src").mkdir(parents=True)
    shutil.copyfile(
        ROOT / "crates/hya-backend/src/bundle_tooling/cli/install/tests/sigstore_fixture.rs",
        signer / "src/sigstore_fixture.rs",
    )
    (signer / "src/main.rs").write_text(SIGNER)
    (signer / "Cargo.toml").write_text(
        '[workspace]\n[package]\nname = "ht19-test-signer"\nversion = "0.0.0"\nedition = "2024"\n'
        '[dependencies]\nbase64 = "0.22"\nhex = "0.4"\nrcgen = "0.13.2"\n'
        'ring = "0.17"\nserde_json = "1"\nserde_json_canonicalizer = "0.4"\n'
        'sha2 = "0.10"\nx509-cert = "0.2"\n'
    )
    advisories = destination / "v2/advisories.json"
    pairs = [advisories, advisories.with_suffix(".json.sigstore.json")]
    signed = set()
    for manifest in sorted((destination / "v2/bundles").glob("*/*.json")):
        metadata = read_json(manifest)
        metadata["trust_tier"] = "official"
        for release in metadata["versions"]:
            for artifact in release["artifacts"]:
                filename = artifact["filename"]
                proof = filename + ".sigstore.json"
                artifact["sigstore_bundle_url"] = "v2/artifacts/" + proof
                if filename not in signed:
                    pairs.extend((archives / filename, destination / "v2/artifacts" / proof))
                    signed.add(filename)
        manifest.write_text(json.dumps(metadata, indent=2) + "\n")
    if signed != {archive.name for archive in archives.glob("*.hyabundle")} or len(signed) != 31:
        raise ValueError("scratch registry must sign the 31 matching input archives")
    index = destination / "v2/index.json"
    metadata = read_json(index)
    for bundle in metadata["bundles"]:
        bundle["trust_tier"] = "official"
    index.write_text(json.dumps(metadata, indent=2) + "\n")
    env = {**os.environ, "CARGO_TARGET_DIR": str(ROOT / "target")}
    subprocess.run(["cargo", "run", "--quiet", "--offline",
                    "--manifest-path", signer / "Cargo.toml", "--", root, advisories, *pairs],
                   check=True, env=env, cwd=scratch)
    return destination, len(signed)


def install(args, tmp):
    root = args.home / "test-trust-root.json"
    registry, archives_signed = sign_registry(args.registry, args.artifacts, tmp, root)
    profile = read_json(registry / "v2/profiles/default.json")["bundles"]
    if len(profile) != 21:
        raise ValueError(f"expected 21 profile entries, got {len(profile)}")
    requests = []
    handler = functools.partial(Registry, registry=registry, artifacts=args.artifacts,
                                requests=requests)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        with_server = threading.Thread(target=server.serve_forever)
        with_server.start()
        url = f"http://127.0.0.1:{server.server_port}"
        env = {
            **os.environ, "HYA_HOME": str(args.home), "HYA_REGISTRY_URL": url,
            "HYA_SIGSTORE_TRUSTED_ROOT": str(root),
            "HYA_DISABLE_LOCAL_DISCOVERY": "1", "HYA_DISABLE_MODELS_FETCH": "1",
        }
        try:
            command = [str(args.hya), "bundle", "install", "--profile", "default", "-y"]
            transcript = run(*command, cwd=tmp, env=env)
            inventory = json.loads(run(args.hya, "bundle", "list", "--scope", "user",
                                       "--json", cwd=tmp, env=env))
        finally:
            server.shutdown()
            with_server.join()
    if sorted(profile) != sorted(f"{row['name']}@{row['version']}" for row in inventory):
        raise ValueError("installed inventory differs from the default profile pins")
    paths = [urlsplit(row["path"]).path for row in requests if row["status"] == 200]
    if ("/.well-known/hya-registry-v2.json" not in paths
            or "/v2/profiles/default.json" not in paths
            or "/v2/advisories.json.sigstore.json" not in paths
            or len({p for p in paths if p.startswith(ARTIFACT_ROUTE) and
                    p.endswith(".hyabundle")}) != len(profile)
            or len({p for p in paths if p.startswith(ARTIFACT_ROUTE) and
                    p.endswith(".sigstore.json")}) != len(profile)):
        raise ValueError("HTTP trace does not show v2 discovery, profile and all artifact downloads")
    db = args.home / "data/bundles/registry.sqlite3"
    with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as conn:
        provenance = dict(conn.execute("SELECT bundle_id, trust_tier FROM installed_bundle"))
    if len(provenance) != len(profile) or set(provenance.values()) != {"official"}:
        raise ValueError("the host did not verify the installed profile as official")
    source_check = run("bash", ".github/scripts/check-retired-native-abi.sh", cwd=ROOT).strip()
    retired = retired_symbols(args.hya)
    if retired:
        raise ValueError(f"retired native symbols in host executable: {retired}")
    with args.hya.open("rb") as binary:
        digest = hashlib.file_digest(binary, "sha256").hexdigest()
    return {
        "schema_version": 1,
        "revision": run("git", "rev-parse", "HEAD", cwd=ROOT).strip(),
        "hya_sha256": digest,
        "trust_root": "isolated Fulcio/Rekor test fixture",
        "signed_archives": archives_signed,
        "install_command": command,
        "install_transcript": transcript,
        "inventory": inventory,
        "installed_provenance": provenance,
        "requests": requests,
        "native_archives": verify_archives(args.registry, args.artifacts, profile, tmp),
        "host_retired_symbols": retired,
        "source_abi_check": source_check,
    }


def distribution(values):
    values = sorted(value for value in values if value is not None)
    if not values:
        return None
    return {
        "n": len(values), "median": statistics.median(values),
        "p95": values[(95 * len(values) + 99) // 100 - 1],
        "p99": values[(99 * len(values) + 99) // 100 - 1],
        "min": values[0], "max": values[-1],
    }


def verify_tool_replay(driver, directory, calls):
    opener = build_opener(ProxyHandler({}))
    cursors = {}
    starts, running, results = {}, {}, {}
    while driver.poll() is None:
        for log in directory.glob("hya-load-driver-*/stdout.log"):
            prefix = "hya server listening on "
            base = next((line.removeprefix(prefix) for line in log.read_text().splitlines()
                         if line.startswith(prefix)), None)
            if base is None:
                continue
            with opener.open(f"{base}/v2/sessions", timeout=5) as response:
                sessions = json.load(response).get("sessions", [])
            for session in sessions:
                sid = session["id"]
                cursor = cursors.get(sid, 0)
                url = f"{base}/v2/sessions/{sid}/events?sinceSeq={cursor}&limit=256"
                with opener.open(url, timeout=5) as response:
                    page = json.load(response)
                for event in page.get("events", []):
                    seq = int(event["seq"])
                    if seq <= cursor:
                        raise ValueError("durable replay sequence failed to advance")
                    cursor = seq
                    start = event.get("partStarted", {})
                    if start.get("kind") == "tool_call":
                        starts[start["callId"]] = seq
                    tool = event.get("toolStateChanged", {})
                    if tool.get("state") == "TOOL_EXECUTION_STATE_RUNNING":
                        running[tool["callId"]] = (seq, event["timeRecorded"])
                    if (tool.get("state") == "TOOL_EXECUTION_STATE_OK"
                            and "synthetic tool result" in tool.get("outputJson", "")):
                        results[tool["callId"]] = (seq, event["timeRecorded"])
                cursors[sid] = int(page.get("nextSeq", cursor))
            if len(results) == calls:
                if starts.keys() != running.keys() or running.keys() != results.keys():
                    raise ValueError("replay did not include matching starts, requests and results")
                if any(not starts[k] < running[k][0] < results[k][0] for k in results):
                    raise ValueError("durable tool boundaries were out of order")
                first = min(datetime.fromisoformat(row[1]) for row in running.values())
                last = max(datetime.fromisoformat(row[1]) for row in results.values())
                return {
                    "part_started": len(starts), "tool_running": len(running),
                    "tool_ok_with_fixture_content": len(results),
                    "first_running_to_last_ok_ms": (last - first).total_seconds() * 1000,
                }
        time.sleep(0.05)
    raise ValueError("the backend exited before all durable tool boundaries could be replayed")


def soak_invalid(sample):
    outcome = sample["outcome"]
    if outcome["status"] != "duration" or outcome["seconds"] < sample["options"]["duration_secs"]:
        return "soak ended before the requested duration"
    if sample["max_commit_stall_secs"] > SOAK_MAX_COMMIT_STALL_SECS:
        return f"soak commit stall of {sample['max_commit_stall_secs']:.3f} s exceeds 30 s"
    if sample["max_wal_bytes"] >= SOAK_WAL_CEILING_BYTES:
        return f"soak WAL reached {sample['max_wal_bytes']} bytes (ceiling is 256 MiB)"
    if outcome["completed_sessions"] == 0:
        return "soak completed no sessions"


def repeat(args):
    if resource.getrlimit(resource.RLIMIT_NOFILE)[0] < 65_536:
        raise SystemExit("HT-19.1 requires a soft file descriptor limit of at least 65,536")
    home = args.home.resolve()
    root = home / "test-trust-root.json"
    command = [
        str(ROOT / "target/release/xtask"), "load-driver",
        "--hya-bin", str(args.hya.resolve()), "--mode", "default",
        "--data-dir", str(home / "data"), "--sigstore-trusted-root", str(root),
        *(args.driver_args[1:] if args.driver_args[:1] == ["--"] else args.driver_args),
    ]
    evidence = {"schema_version": 1, "command": command, "samples": []}
    if args.verify_tool_replay is not None:
        evidence["verify_tool_replay"] = args.verify_tool_replay
    with tempfile.TemporaryDirectory(prefix="hya-ht19-samples-") as tmp:
        report = Path(tmp) / "sample.json"
        for rep in range(1, args.reps + 1):
            report.unlink(missing_ok=True)
            print(f"Starting repetition {rep}/{args.reps}", flush=True)
            replay_error = None
            replay = None
            env = {**os.environ, "TMPDIR": tmp} if args.verify_tool_replay is not None else None
            with subprocess.Popen([*command, "--out", report], cwd=ROOT, text=True,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
                                  env=env) as driver:
                if args.verify_tool_replay is not None:
                    with ThreadPoolExecutor(max_workers=1) as probe:
                        result = probe.submit(verify_tool_replay, driver, Path(tmp),
                                              args.verify_tool_replay)
                        _, stderr = driver.communicate()
                        try:
                            replay = result.result()
                        except (OSError, ValueError) as error:
                            replay_error = str(error)
                else:
                    _, stderr = driver.communicate()
            sample = read_json(report) if report.is_file() else {}
            invalid = None
            if driver.returncode != 0 or not sample:
                invalid = "load-driver failed or produced no report"
            elif sample["outcome"]["failures"] != 0:
                invalid = "load-driver reported failed work"
            elif replay_error:
                invalid = replay_error
            elif sample["peak_active_provider_streams"] == 0:
                invalid = "no provider stream started in the measured window"
            elif (sample["options"]["subscribers"] != "none"
                  and sample["delta_latency_ms"]["samples"] == 0):
                invalid = "no text latency samples from SSE"
            elif sample["load"]["rotate_sessions"]:
                invalid = soak_invalid(sample)
            evidence["samples"].append({
                "exit_code": driver.returncode, "invalid": invalid,
                "stderr": stderr, "sample": sample, "tool_replay": replay,
            })
            args.out.write_text(json.dumps(evidence, indent=2) + "\n")
            valid = [row["sample"] for row in evidence["samples"] if row["invalid"] is None]
            metrics = {
                "text_p95_ms": lambda s: s["delta_latency_ms"]["p95"],
                "text_p99_ms": lambda s: s["delta_latency_ms"]["p99"],
                "step_p95_ms": lambda s: s["step_latency_ms"]["p95"],
                "step_p99_ms": lambda s: s["step_latency_ms"]["p99"],
                "peak_rss_mib": lambda s: s["peak_rss_mib"],
                "tokens_per_sec": lambda s: s["emitted_logical_tokens"] / s["outcome"]["seconds"],
                "delivered_fraction": lambda s: (
                    s["delta_latency_ms"]["samples"] / s["emitted_delta_frames"]
                    if s["emitted_delta_frames"] else None
                ),
                "peak_active_provider_streams": lambda s: s["peak_active_provider_streams"],
                "live_appends_max_1s": lambda s: max(
                    (row["live_part_appended_frames_max_1s"] for row in s["streams"]
                     if row["live_part_appended_frames_max_1s"] is not None), default=None
                ),
                "observed_tool_results": lambda s: s["observed_tool_results"],
                "verified_fixture_reads": lambda s: s["verified_fixture_reads"],
                "peak_wal_bytes": lambda s: s["max_wal_bytes"],
                "max_commit_stall_secs": lambda s: s["max_commit_stall_secs"],
                "offered_turns": lambda s: s["offered_turns"],
                "accepted_turns": lambda s: s["accepted_turns"],
                "http_429": lambda s: s["http_429"],
                "grpc_resource_exhausted": lambda s: s["grpc_resource_exhausted"],
                "terminal_overload": lambda s: s["terminal_overload"],
            }
            evidence["statistics"] = {
                metric: distribution(select(sample) for sample in valid)
                for metric, select in metrics.items()
            }
            args.out.write_text(json.dumps(evidence, indent=2) + "\n")
            if invalid is not None:
                raise SystemExit(f"{invalid}\n{stderr}")


def soak(args):
    args.reps = 1
    args.verify_tool_replay = None
    args.driver_args = [
        "--preset", "target", "--depth-streams", "450", "25", "25",
        "--config-overlay", str(ROOT / "scripts/ht19-overlays/soak.toml"),
        "--tool-streams", "1", "--tool-calls-per-step", "2560",
        "--tokens-per-frame", "50", "--tokens-per-step", "125000",
        # Pace one full tool batch into the 300-second window.
        "--tool-tokens-per-step", "800000",
        "--subscribers", "global", "--grpc-subscriber", "--replay-readers", "8",
        "--rotate-sessions", "--duration", str(args.duration),
        "--timeout-secs", str(args.duration + 130),
    ]
    repeat(args)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    install_parser = commands.add_parser("install")
    install_parser.add_argument("--registry", type=Path, required=True)
    install_parser.add_argument("--artifacts", type=Path, required=True)
    repeat_parser = commands.add_parser("repeat")
    repeat_parser.add_argument("--reps", type=int, default=5)
    repeat_parser.add_argument("--verify-tool-replay", type=int, metavar="CALLS",
                               help="Verify ordered durable tool boundaries while the backend lives")
    repeat_parser.add_argument("driver_args", nargs=argparse.REMAINDER)
    soak_parser = commands.add_parser("soak", help="Measure the rotating half-target profile")
    soak_parser.add_argument("--duration", type=int, default=300, metavar="SECONDS")
    for subparser in (install_parser, repeat_parser, soak_parser):
        subparser.add_argument("--hya", type=Path, default=ROOT / "target/release/hya")
        subparser.add_argument("--home", type=Path, required=True,
                               help="Isolated HYA_HOME containing the signed offline registry")
        subparser.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    if args.command == "repeat":
        if args.reps < 1:
            parser.error("reps must be positive")
        if args.verify_tool_replay is not None and args.verify_tool_replay < 1:
            parser.error("verify-tool-replay must be positive")
        repeat(args)
        return
    if args.command == "soak":
        if args.duration < 300:
            parser.error("the half-target soak requires at least 300 seconds")
        soak(args)
        return
    for key in ("hya", "registry", "artifacts", "home"):
        setattr(args, key, getattr(args, key).resolve())
    args.home.mkdir(parents=True)
    with tempfile.TemporaryDirectory(prefix="hya-ht19-registry-") as directory:
        evidence = install(args, Path(directory))
    args.out.write_text(json.dumps(evidence, indent=2) + "\n")
    print(f"Installed {len(evidence['inventory'])} bundles; "
          f"verified {len(evidence['native_archives'])} ABI v3 libraries")


if __name__ == "__main__":
    main()
