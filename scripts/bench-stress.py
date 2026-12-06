#!/usr/bin/env python3
"""Unified stress-benchmark orchestrator, <10ms SLA evaluator, and BEFORE/AFTER diff tool.

Usage:
  python3 scripts/bench-stress.py --out /tmp/hya-bench-before.json
  python3 scripts/bench-stress.py --out /tmp/hya-bench-after.json
  python3 scripts/bench-stress.py --compare /tmp/hya-bench-before.json /tmp/hya-bench-after.json
"""

from __future__ import annotations

import argparse
import json
import os
import resource
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
TUI_DIR = ROOT / "packages/hya-tui"

BUILD_ENV = {
    "CARGO_PROFILE_RELEASE_OPT_LEVEL": "2",
    "CARGO_PROFILE_RELEASE_LTO": "thin",
    "CARGO_PROFILE_RELEASE_CODEGEN_UNITS": "4",
}


def raise_nofile() -> tuple[int, int]:
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    target = 4096 if hard == resource.RLIM_INFINITY else min(4096, hard)
    if soft != resource.RLIM_INFINITY and soft < target:
        resource.setrlimit(resource.RLIMIT_NOFILE, (target, hard))
        soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    return soft, hard


def git_rev() -> str:
    try:
        return subprocess.check_output(
            ["git", "rev-parse", "--short", "HEAD"], cwd=ROOT, text=True
        ).strip()
    except Exception:
        return "unknown"


def run_build(skip_build: bool) -> None:
    if skip_build:
        return
    env = {**os.environ, **BUILD_ENV}
    print("[bench] Building hya binary + Tier 1 & Tier 2 examples (opt-level=2, thin LTO)...", file=sys.stderr, flush=True)
    cmd = [
        "cargo",
        "build",
        "--release",
        "-p",
        "hya-backend",
        "--bin",
        "hya",
        "--example",
        "bench_pipeline",
        "-p",
        "hya-e2e",
        "--example",
        "bench_e2e_server",
    ]
    subprocess.run(cmd, cwd=ROOT, env=env, check=True)
    if not (TUI_DIR / "node_modules").exists():
        print("[bench] Installing packages/hya-tui dependencies...", file=sys.stderr, flush=True)
        subprocess.run(["bun", "install", "--frozen-lockfile"], cwd=TUI_DIR, check=True)


def run_json_step(name: str, cmd: list[str], cwd: Path, timeout_s: int) -> dict[str, Any]:
    print(f"[bench] Running {name}: {' '.join(cmd)}", file=sys.stderr, flush=True)
    t0 = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            cwd=cwd,
            capture_output=True,
            text=True,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired as exc:
        stderr = (exc.stderr or b"").decode(errors="replace")
        return {
            "status": "timeout",
            "error": f"exceeded hard wall-clock timeout {timeout_s}s",
            "wall_secs": round(time.monotonic() - t0, 3),
            "stderr_tail": stderr[-1000:],
        }
    wall = round(time.monotonic() - t0, 3)
    if proc.returncode != 0:
        return {
            "status": "failed",
            "returncode": proc.returncode,
            "wall_secs": wall,
            "stdout_tail": proc.stdout[-1000:],
            "stderr_tail": proc.stderr[-1000:],
        }
    # Extract the JSON object from stdout (ignoring any stray leading log lines).
    text = proc.stdout.strip()
    idx = text.find("{")
    if idx < 0:
        return {
            "status": "parse_error",
            "wall_secs": wall,
            "stdout_tail": text[-1000:],
            "stderr_tail": proc.stderr[-1000:],
        }
    data = json.loads(text[idx:])
    data["wall_secs"] = wall
    return data


def get_path(d: Any, path: str, default: Any = None) -> Any:
    cur = d
    for part in path.split("."):
        if isinstance(cur, dict) and part in cur:
            cur = cur[part]
        else:
            return default
    return cur


def evaluate_sla(
    report: dict[str, Any],
    *,
    target_subagents: int = 200,
    target_tps: int = 5000,
    target_tools_per_sec: int = 100,
) -> list[dict[str, Any]]:
    checks: list[tuple[str, Any, str, bool]] = []

    def add(name: str, val: Any, limit_desc: str, ok: bool) -> None:
        checks.append((name, val, limit_desc, ok))

    def latency_ok(parent: Any, path: str, max_limit: float = 10.0) -> tuple[Any, bool]:
        val = get_path(parent, f"{path}.max_ms")
        samples = get_path(parent, f"{path}.samples")
        has_samples = isinstance(samples, int) and samples > 0
        ok = has_samples and isinstance(val, (int, float)) and val < max_limit
        return val, ok

    t1 = report.get("tier1", {})
    s1 = get_path(t1, "scenarios.s1_store_projection", {})
    s2 = get_path(t1, "scenarios.s2_engine_single_stream_tools", {})
    s3 = get_path(t1, "scenarios.s3_engine_subagent_storm", {})

    v, ok = latency_ok(s1, "append_latency")
    add("T1/S1 append_events max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v, ok = latency_ok(s1, "projection_read_latency")
    add("T1/S1 read_projection max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v = get_path(s1, "write_queue.degraded")
    add("T1/S1 write_queue degraded", v, "== False", v is False)

    v, ok = latency_ok(s2, "event_bus.emit_to_bus_latency")
    add("T1/S2 emit->bus max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v = get_path(s2, "event_bus.lagged_dropped")
    add("T1/S2 EventBus dropped", v, "== 0", v == 0)
    v = get_path(s2, "achieved_tools_per_sec")
    add("T1/S2 tools/sec", v, ">= 100", isinstance(v, (int, float)) and v >= 100.0)

    v = get_path(s3, "status")
    add("T1/S3 storm status", v, "== completed", v == "completed")
    v, ok = latency_ok(s3, "event_bus.emit_to_bus_latency")
    add("T1/S3 emit->bus max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v = get_path(s3, "event_bus.lagged_dropped")
    add("T1/S3 EventBus dropped", v, "== 0", v == 0)
    v = get_path(s3, "subagents_completed")
    add(
        "T1/S3 subagents completed",
        v,
        f">= {target_subagents}",
        isinstance(v, int) and v >= target_subagents,
    )

    t2 = report.get("tier2", {})
    v = get_path(t2, "status")
    add("T2 E2E status", v, "== completed", v == "completed")
    v, ok = latency_ok(t2, "sse.foreground_latency")
    add("T2 E2E fg SSE max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v = get_path(t2, "sse.foreground_resyncs")
    add("T2 E2E fg SSE resyncs", v, "== 0", v == 0)
    v, ok = latency_ok(t2, "http_projections.get_messages_latency")
    add("T2 HTTP GET /messages max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v, ok = latency_ok(t2, "http_projections.get_sessions_latency")
    add("T2 HTTP GET /sessions max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v, ok = latency_ok(t2, "http_projections.interactive_patch_latency")
    add("T2 HTTP PATCH max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v = get_path(t2, "throughput.subagents_completed")
    add(
        "T2 subagents completed",
        v,
        f">= {target_subagents}",
        isinstance(v, int) and v >= target_subagents,
    )
    v = get_path(t2, "throughput.turns_failed")
    add("T2 turns failed", v, "== 0", v == 0)
    v = get_path(t2, "throughput.turns_cancelled")
    add("T2 turns cancelled", v, "== 0", v == 0)
    v = get_path(t2, "throughput.turn_errors")
    add("T2 turn errors", v, "== 0", v == 0)
    v = get_path(t2, "throughput.http_5xx")
    add("T2 HTTP 5xx", v, "== 0", v == 0)
    received = get_path(t2, "throughput.global_received_tokens")
    elapsed = get_path(t2, "elapsed_secs")
    v = round(received / elapsed, 3) if isinstance(received, int) and elapsed else None
    add(
        "T2 global receiver achieved_tps",
        v,
        f">= {target_tps}",
        isinstance(v, (int, float)) and v >= float(target_tps),
    )
    v = get_path(t2, "resources.peak_rss_mib")
    add("T2 peak RSS MiB", v, "< 512 MiB", isinstance(v, (int, float)) and v < 512.0)

    coverage = report.get("p0", {})
    for size in (50, 1):
        frame = coverage.get(f"frames_{size}", {})
        name = f"P0 {size} token/frame"
        v = get_path(frame, "status")
        add(f"{name} status", v, "== completed", v == "completed")
        streamed = get_path(frame, "frame_stream.emitted_tokens")
        offered = get_path(frame, "frame_stream.offered_tokens")
        add(f"{name} emitted tokens", streamed, f"== offered ({offered})",
            isinstance(offered, int) and offered > 0 and streamed == offered)
        emitted_frames = get_path(frame, "frame_stream.emitted_text_frames")
        expected_frames = (offered + size - 1) // size if isinstance(offered, int) else None
        add(f"{name} emitted frames", emitted_frames, f"== {expected_frames}",
            expected_frames is not None and expected_frames > 0 and emitted_frames == expected_frames)
        for subscriber in ("foreground", "global"):
            v = get_path(frame, f"frame_stream.delivered_{subscriber}_tokens")
            add(f"{name} {subscriber} delivered tokens", v,
                f"== emitted ({streamed})", isinstance(streamed, int) and streamed > 0 and v == streamed)
            v = get_path(frame, f"sse.{subscriber}_resyncs")
            add(f"{name} {subscriber} resyncs", v, "== 0", v == 0)
            v = get_path(frame, f"sse.{subscriber}_latency.samples")
            add(f"{name} {subscriber} latency samples", v, f"== emitted frames ({emitted_frames})",
                isinstance(emitted_frames, int) and emitted_frames > 0 and v == emitted_frames)
        v = get_path(frame, "frame_stream.delivered_tokens_per_producer_sec")
        add(f"{name} delivered tokens/producer second", v, f">= {target_tps}",
            isinstance(v, (int, float)) and v >= target_tps)
        v = get_path(frame, "throughput.root_turns_completed")
        add(f"{name} completed turn", v, "== 1", v == 1)

    for profile in ("read", "bash", "mcp"):
        tools = coverage.get(profile, {})
        v = get_path(tools, "status")
        add(f"P0 {profile} status", v, "== completed", v == "completed")
        for metric in ("durable_completions_per_sec", "min_durable_completions_per_load_second"):
            v = get_path(tools, f"tools.{metric}")
            add(f"P0 {profile} {metric}", v, f">= {target_tools_per_sec}",
                isinstance(v, (int, float)) and v >= target_tools_per_sec)
        offered = get_path(tools, "throughput.emitted_tool_calls")
        v = get_path(tools, "tools.durable_completions")
        add(f"P0 {profile} durable completions", v, f"== offered ({offered})",
            isinstance(offered, int) and offered > 0 and v == offered)
        for metric in ("tools.durable_tool_errors", "tools.overloaded_tool_errors",
                       "tools.requests_without_terminal_result",
                       "throughput.overloaded_turn_failures", "throughput.turn_errors"):
            v = get_path(tools, metric)
            add(f"P0 {profile} {metric}", v, "== 0", v == 0)

    v = get_path(t2, "throughput.peak_simultaneously_active_descendant_sessions")
    add("P0 peak simultaneously active descendants", v, f">= {target_subagents}",
        isinstance(v, int) and v >= target_subagents)
    v = get_path(t2, "throughput.overloaded_turn_failures")
    add("P0 storm overloaded turns", v, "== 0", v == 0)
    v = get_path(t2, "sse.global_resyncs")
    add("P0 storm global resyncs", v, "== 0", v == 0)
    v = get_path(t2, "resources.max_commit_progress_gap_ms")
    add("P0 storm max commit progress gap", v, "<= 30000 ms",
        isinstance(v, (int, float)) and 0 < v <= 30_000)
    v = get_path(t2, "resources.peak_open_fds")
    add("P0 storm sampled peak open FDs", v, "> 0", isinstance(v, int) and v > 0)

    t3 = report.get("tier3", {})
    v, ok = latency_ok(t3, "latencies.event_loop_lag")
    add("T3 TUI event_loop_lag max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v, ok = latency_ok(t3, "latencies.frame_render")
    add("T3 TUI frame_render max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v, ok = latency_ok(t3, "latencies.input_to_render")
    add("T3 TUI input_to_render max_ms", v, "< 10.0 ms (samples > 0)", ok)
    v = get_path(t3, "http_fetches.max_inflight_messages")
    add("T3 TUI max inflight /messages", v, "<= 1", isinstance(v, int) and v <= 1)

    return [{"metric": m, "value": val, "threshold": lim, "pass": ok} for m, val, lim, ok in checks]


def print_summary(report: dict[str, Any]) -> None:
    print("\n| Metric | Value | Threshold | SLA |")
    print("| --- | --- | --- | --- |")
    for row in report.get("sla_checks", []):
        status = "PASS" if row["pass"] else "FAIL"
        print(f"| {row['metric']} | {row['value']} | {row['threshold']} | {status} |")


def compare(before_path: Path, after_path: Path) -> int:
    before = json.loads(before_path.read_text())
    after = json.loads(after_path.read_text())
    b_map = {r["metric"]: r for r in before.get("sla_checks", [])}
    a_map = {r["metric"]: r for r in after.get("sla_checks", [])}
    print(f"# Stress Benchmark Comparison ({before.get('git_rev')} -> {after.get('git_rev')})\n")
    print("| Metric | Before | After | Threshold | After SLA |")
    print("| --- | --- | --- | --- | --- |")
    all_pass = True
    for metric, a_row in a_map.items():
        b_val = b_map.get(metric, {}).get("value", "-")
        a_val = a_row["value"]
        ok = a_row["pass"]
        all_pass = all_pass and ok
        print(f"| {metric} | {b_val} | {a_val} | {a_row['threshold']} | {'PASS' if ok else 'FAIL'} |")
    return 0 if all_pass else 1


def main() -> int:
    parser = argparse.ArgumentParser(description="Run or compare hya <10ms stress benchmarks.")
    parser.add_argument("--out", type=Path, help="Write JSON report to path")
    parser.add_argument("--compare", nargs=2, type=Path, metavar=("BEFORE", "AFTER"))
    parser.add_argument("--skip-build", action="store_true")
    parser.add_argument("--duration-secs", type=int, default=5)
    parser.add_argument("--subagents", type=int, default=200)
    parser.add_argument("--tps", type=int, default=5000)
    parser.add_argument("--tools-per-sec", type=int, default=100,
                        help="Minimum durable completions per second for each P0 tool profile")
    parser.add_argument(
        "--allow-sla-failure",
        action="store_true",
        help="Exit 0 even when SLA checks fail (for recording baseline snapshots).",
    )
    args = parser.parse_args()

    if args.compare:
        return compare(args.compare[0], args.compare[1])

    if min(args.duration_secs, args.tps, args.tools_per_sec) < 1 or args.subagents < 0:
        parser.error("duration and rates must be positive, and subagents must be nonnegative")

    soft, hard = raise_nofile()
    run_build(args.skip_build)

    release = ROOT / os.environ.get("CARGO_TARGET_DIR", "target") / "release"
    t1_bin = release / "examples/bench_pipeline"
    t2_bin = release / "examples/bench_e2e_server"
    hya_bin = release / "hya"

    tier1 = run_json_step(
        "Tier 1 (backend pipeline)",
        [
            str(t1_bin),
            "--duration-secs",
            str(args.duration_secs),
            "--tps",
            str(args.tps),
            "--subagents",
            str(args.subagents),
            "--timeout-secs",
            str(args.duration_secs + 45),
            "--json",
        ],
        ROOT,
        timeout_s=3 * args.duration_secs + 110,
    )
    e2e_cmd = [
        str(t2_bin),
        "--hya-bin", str(hya_bin),
        "--duration-secs", str(args.duration_secs),
        "--tps", str(args.tps),
        "--subagents", str(args.subagents),
        "--timeout-secs", str(args.duration_secs + 50),
        "--json",
    ]
    tier2 = run_json_step(
        "Tier 2 (E2E HTTP/SSE server)",
        [*e2e_cmd, "--child-stream-secs", str(args.duration_secs)],
        ROOT,
        timeout_s=args.duration_secs + 90,
    )
    p0 = {}
    for size in (50, 1):
        p0[f"frames_{size}"] = run_json_step(
            f"P0 ({size} token/frame)",
            [*e2e_cmd, "--profile", "frames", "--tokens-per-frame", str(size)],
            ROOT,
            timeout_s=args.duration_secs + 90,
        )
    for profile in ("read", "bash", "mcp"):
        p0[profile] = run_json_step(
            f"P0 ({profile} tools)", [*e2e_cmd, "--profile", profile],
            ROOT, timeout_s=args.duration_secs + 90,
        )
    tier3 = run_json_step(
        "Tier 3 (TUI stress)",
        [
            "bun",
            "run",
            "bench/stress.ts",
            "--duration-ms",
            str(args.duration_secs * 1000),
            "--tps",
            str(args.tps),
            "--subagents",
            str(args.subagents),
            "--json",
        ],
        TUI_DIR,
        timeout_s=args.duration_secs + 55,
    )

    report = {
        "schema_version": 1,
        "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "git_rev": git_rev(),
        "nofile_limit": {"soft": soft, "hard": hard},
        "build_env": BUILD_ENV,
        "tier1": tier1,
        "tier2": tier2,
        "tier3": tier3,
        "p0": p0,
    }
    report["sla_checks"] = evaluate_sla(
        report,
        target_subagents=args.subagents,
        target_tps=args.tps,
        target_tools_per_sec=args.tools_per_sec,
    )
    all_pass = all(row["pass"] for row in report["sla_checks"])
    report["sla_pass"] = all_pass

    if args.out:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(report, indent=2) + "\n")
        print(f"[bench] Wrote report to {args.out}", file=sys.stderr)

    print_summary(report)
    if not all_pass and not args.allow_sla_failure:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
