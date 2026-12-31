"""Restore and snapshot the disposable Linux workspace cache used by CI."""

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
import time


INDEX = ".hya-mtime.json"
WATCHED = (Path("proto/hya/v2"), Path("proto/hya/relay/v1"))


def tracked_files():
    records = subprocess.check_output(["git", "ls-files", "--stage", "--eol", "-z"])
    for entry in records.split(b"\0"):
        if not entry:
            continue
        mode, _, raw = entry.split(b"\t", 2)
        path = Path(os.fsdecode(raw))
        if mode.startswith(b"100") and mode.endswith(b" 0") and not path.is_symlink():
            yield path, os.fsdecode(entry)


def directory_ids(root, files):
    """Yield identities only for real directories with entirely known contents."""
    if any(p.is_symlink() for p in (root, *root.parents)):
        return

    def visit(path):
        entries = []
        children = []
        for child in sorted(path.iterdir()):
            mode = child.lstat().st_mode
            if stat.S_ISDIR(mode):
                digest, dirs = visit(child)
                if digest is None:
                    return None, []
                children.extend(dirs)
                entries.append(("dir", child.name, digest))
            elif stat.S_ISREG(mode) and child in files:
                entries.append(("file", child.name, files[child]))
            else:
                # Cargo scans all descendants, not just the ones in the Git index.
                return None, []
        digest = hashlib.sha256(json.dumps(entries, ensure_ascii=True).encode()).hexdigest()
        children.append((path, digest))
        return digest, children

    if root.is_dir():
        _, directories = visit(root)
        yield from directories


def compatibility():
    value = os.environ["WORKSPACE_CACHE_COMPAT"]
    if not re.fullmatch(r"[0-9a-f]{64}", value):
        raise ValueError("invalid workspace cache fingerprint")
    return value


def read_index(cache, compat, now):
    matched = os.environ.get("MATCHED_KEY", "")
    if not matched or not (cache / "CACHEDIR.TAG").is_file():
        return None
    try:
        data = json.loads((cache / INDEX).read_text(encoding="utf-8"))
        if not isinstance(data, dict) or data.get("compat") != compat:
            return None
        if type(data.get("created_ns")) is not int or not 0 < data["created_ns"] < now:
            return None
        if not all(isinstance(data.get(k), dict) for k in ("files", "directories")):
            return None
        return data
    except (ValueError, OSError):
        return None


def restore_mtime(path, stamp, now):
    if type(stamp) is int and 0 < stamp <= now:
        os.utime(path, ns=(path.stat().st_atime_ns, stamp))
        return 1
    return 0


def prepare(target, cache):
    compat = compatibility()
    publish = os.environ.get("WORKSPACE_CACHE_PUBLISH") == "true"
    now = time.time_ns()
    old = read_index(cache, compat, now)
    if old is not None:
        if target.exists() or subprocess.run(["git", "diff", "--quiet", "HEAD", "--"]).returncode:
            old = None
            # Do not index a dirty checkout for publication or put restored outputs in it.
            publish = False
    if publish and subprocess.run(["git", "diff", "--quiet", "HEAD", "--"]).returncode:
        publish = False
    if old is not None:
        cache.rename(target)
        (target / INDEX).unlink()
    elif cache.exists():
        shutil.rmtree(cache)
    with Path(os.environ["GITHUB_OUTPUT"]).open("a", encoding="utf-8") as output:
        print(f"registry_only={str(old is not None).lower()}", file=output)
        print(f"publish={str(publish).lower()}", file=output)
    print(f"Workspace cache: {os.environ.get('MATCHED_KEY') or 'miss'}, usable={old is not None}")
    if old is None and not publish:
        return

    files = dict(tracked_files())
    stamps = {}
    restored = 0
    for path, key in files.items():
        if old is not None:
            restored += restore_mtime(path, old["files"].get(key), now)
        stamps[key] = path.stat().st_mtime_ns
    print(f"Restored source timestamps: {restored}/{len(stamps)}")

    dirs = {}
    restored = 0
    for root in WATCHED:
        for path, digest in directory_ids(root, files):
            key = f"{path.as_posix()}:{digest}"
            if old is not None:
                restored += restore_mtime(path, old["directories"].get(key), now)
            dirs[key] = path.stat().st_mtime_ns
    print(f"Restored watched directory timestamps: {restored}/{len(dirs)}")
    if publish:
        index = dict(compat=compat, created_ns=now, files=stamps, directories=dirs)
        (cache.parent / INDEX).write_text(json.dumps(index, sort_keys=True), encoding="utf-8")


def clear_outputs(target, _cache):
    # Cargo recreates these public paths from fingerprinted outputs, but leaves
    # old ones in place for skipped targets (e.g. disabled required-features).
    debug = target / "debug"
    for name in (
        "hya", "xtask", "hya-abi-v3-conformance",
        "libhya_cli_driver_example.so", "libhya_mini_agents_example.so",
    ):
        (debug / name).unlink(missing_ok=True)
    for example in (
        "conformance_v3", "native_v3", "test_v3_host_peer", "test_v3_provider_peer",
        "test_bus_client", "test_bus_a", "test_bus_b", "test_bus_layer", "test_bus_stream",
    ):
        (debug / "examples" / f"lib{example}.so").unlink(missing_ok=True)


def snapshot(target, cache):
    # Clean a hard-linked copy only; later tests need the original binaries.
    shutil.copytree(target, cache, symlinks=True, copy_function=os.link)
    (cache.parent / INDEX).rename(cache / INDEX)
    subprocess.run(
        ["cargo", "clean", "--offline", "--target-dir", cache, "-p", "hya-backend"],
        check=True,
    )
    if (cache / "debug/hya").exists() or (cache / "debug/libhya_backend.rlib").exists():
        raise RuntimeError("backend still present in workspace snapshot")
    if not (cache / "CACHEDIR.TAG").is_file() or not (target / "debug/hya").is_file():
        raise RuntimeError("missing cache tag or live backend")
    check_budget(cache)


def check_budget(cache, limit=768 * 1024**2):
    # Measure the zstd stream, not the uncompressed target tree. A normal
    # workspace already exceeds 3 GiB. Keep no second archive on the runner.
    compressed = int(subprocess.check_output(
        ["bash", "-o", "pipefail", "-c",
         'tar --format=posix -cf - -C "$1" "$2" | zstd -q -T0 -c | wc -c',
         "snapshot", cache.parent, cache.name]
    ))
    print(f"Workspace snapshot compressed preflight: {compressed} bytes")
    if compressed > limit:
        raise RuntimeError(f"workspace snapshot exceeds compressed budget of {limit} bytes")


if __name__ == "__main__":
    operation = {"prepare": prepare, "clear-outputs": clear_outputs, "snapshot": snapshot}[sys.argv[1]]
    operation(Path(os.environ["CARGO_TARGET_DIR"]), Path(os.environ["RUNNER_TEMP"]) / "hya-workspace")
