"""Prepare a Cargo cache on a fresh runner and snapshot it without hya-backend."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time


INDEX = ".hya-mtime.json"


def tracked_files():
    # A new checkout gives unchanged Rust inputs newer mtimes than cached outputs.
    # Include path, blob, mode and checkout line endings in the identity.
    records = subprocess.check_output(["git", "ls-files", "--stage", "--eol", "-z"])
    for entry in records.split(b"\0"):
        if not entry:
            continue
        mode, _, raw = entry.split(b"\t", 2)
        path = Path(os.fsdecode(raw))
        if mode.startswith(b"100") and mode.endswith(b" 0") and not path.is_symlink():
            yield os.fsdecode(entry), path


def prepare(target, cache):
    matched = os.environ.get("MATCHED_KEY", "")
    main = os.environ["GITHUB_REF"] == "refs/heads/main"
    old = {}
    if matched and (cache / INDEX).is_file() and (cache / "CACHEDIR.TAG").is_file():
        try:
            old = json.loads((cache / INDEX).read_text())
        except (ValueError, OSError):
            old = {}
    reuse = bool(old) and isinstance(old, dict)
    print(f"Workspace cache: {matched or 'miss'}, usable={reuse}")
    with Path(os.environ["GITHUB_OUTPUT"]).open("a") as output:
        print(f"registry_only={str(main or reuse).lower()}", file=output)
    if reuse:
        subprocess.run(["git", "diff", "--quiet", "HEAD", "--"], check=True)
        cache.rename(target)
        (target / INDEX).unlink()
    else:
        if cache.exists():
            shutil.rmtree(cache)
        if not main:
            return

    now = time.time_ns()
    stamps = {}
    restored = 0
    for key, path in tracked_files():
        stamp = old.get(key) if reuse else None
        if isinstance(stamp, int) and 0 < stamp <= now:
            os.utime(path, ns=(path.stat().st_atime_ns, stamp))
            restored += 1
        stamps[key] = path.stat().st_mtime_ns
    print(f"Restored source timestamps: {restored}/{len(stamps)}")
    if main:
        # Cargo only creates CACHEDIR.TAG when it creates target itself.
        (cache.parent / INDEX).write_text(json.dumps(stamps, sort_keys=True))


def snapshot(target, cache):
    # Clean a hard-linked copy only. Later tests still need the original binaries.
    subprocess.run(["cp", "-al", target, cache], check=True)
    (cache.parent / INDEX).rename(cache / INDEX)
    subprocess.run(
        ["cargo", "clean", "--offline", "--target-dir", cache, "-p", "hya-backend"],
        check=True,
    )
    if (cache / "debug/hya").exists() or (cache / "debug/libhya_backend.rlib").exists():
        raise RuntimeError("backend still present in workspace snapshot")
    if not (cache / INDEX).is_file() or not (target / "debug/hya").is_file():
        raise RuntimeError("missing timestamp index or live backend")


if __name__ == "__main__":
    operation = {"prepare": prepare, "snapshot": snapshot}[sys.argv[1]]
    operation(Path(os.environ["CARGO_TARGET_DIR"]), Path(os.environ["RUNNER_TEMP"]) / "hya-workspace")
