#!/usr/bin/env python3
"""Cross-run the current Native ABI v3 peers and published kit binaries."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile
import tomllib


SUMS = "ABI-SDK-SHA256SUMS"
TAG = re.compile(r"v(\d+)\.(\d+)\.(\d+)(-[\dA-Za-z.-]+)?")


def recent_kits(releases, version, target):
    """Keep the latest eligible published kit from each host minor."""
    kit_pattern = re.compile(rf"hya-abi-v3-kit-3\.\d+\.\d+(?:-[\w.-]+)?-{re.escape(target)}\.tar\.gz")
    kept = {}
    for release in releases:
        match = TAG.fullmatch(release["tag_name"])
        if release["draft"] or not match:
            continue
        host = tuple(map(int, match.groups()[:3]))
        major, minor, _ = host
        if major != version[0] or not version[1] - 3 <= minor <= version[1] or host > version:
            continue
        kit = next((asset for asset in release["assets"] if kit_pattern.fullmatch(asset["name"])), None)
        if kit is None:
            continue
        # A final release supersedes prereleases of the same version.
        key = (host, not match[4], release["published_at"])
        if minor not in kept or key > kept[minor][0]:
            kept[minor] = key, release["tag_name"], kit
    for _, tag, kit in sorted(kept.values(), reverse=True):
        yield tag, kit


def download(repo, tag, name, directory):
    subprocess.run(
        ["gh", "release", "download", tag, "--repo", repo, "--pattern", name, "--dir", directory],
        check=True,
    )
    return Path(directory) / name


def verified_kit(repo, tag, kit, cache):
    name = kit["name"]
    with tempfile.TemporaryDirectory(dir=cache) as scratch:
        checksums = download(repo, tag, SUMS, scratch)
        expected = [
            fields[0]
            for line in checksums.read_text().splitlines()
            if len(fields := line.split(maxsplit=1)) == 2
            and fields[1].removeprefix("*").removeprefix("./") == name
        ]
        if len(expected) != 1 or not re.fullmatch(r"[0-9a-f]{64}", expected[0]):
            raise ValueError(f"{tag}: missing or invalid {SUMS} entry for {name}")

        archive = cache / f'{kit["id"]}-{name}'

        def matches(path):
            with path.open("rb") as stream:
                return hashlib.file_digest(stream, "sha256").hexdigest() == expected[0]

        if not archive.exists() or not matches(archive):
            fetched = download(repo, tag, name, scratch)
            if not matches(fetched):
                raise ValueError(f"{tag}: SHA-256 mismatch for {name}")
            fetched.replace(archive)
        print(f"{tag}: verified SHA-256 {expected[0]}  {name}", flush=True)
        return archive


def cross_run(archive, current, target):
    suffix = "dylib" if target.endswith("-apple-darwin") else "so"
    names = ("hya-abi-v3-conformance", f"conformance-c.{suffix}", f"conformance-rust.{suffix}")
    with tempfile.TemporaryDirectory() as scratch, tarfile.open(archive, "r:gz") as tar:
        paths = []
        for name in names:
            member = tar.getmember(name)
            if not member.isfile():
                raise ValueError(f"{archive}: expected regular file {name}")
            path = Path(scratch) / name
            with tar.extractfile(member) as stream:
                path.write_bytes(stream.read())
            paths.append(path)
        old_host, old_c, old_rust = paths
        old_host.chmod(0o755)
        for host, peer in [
            (current / "host", old_c),
            (current / "host", old_rust),
            (old_host, current / f"c.{suffix}"),
            (old_host, current / f"rust.{suffix}"),
        ]:
            print(f"+ {host} {peer}", flush=True)
            subprocess.run([host, peer], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default="chrono-foundry/hya")
    parser.add_argument("--target", required=True)
    parser.add_argument("--offline", action="store_true")
    args = parser.parse_args()
    if args.offline or os.environ.get("CARGO_NET_OFFLINE") == "true":
        print("Offline: skipping published ABI v3 kits")
        return
    try:
        releases = subprocess.check_output(
            ["gh", "api", "--paginate", "--slurp", f"repos/{args.repo}/releases?per_page=100"],
            text=True,
            timeout=30,
        )
    except (FileNotFoundError, subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        if os.environ.get("GITHUB_ACTIONS") == "true":
            raise SystemExit(f"Release lookup failed in CI: {error}") from error
        print(f"Release lookup unavailable, skipping published ABI v3 kits ({error})")
        return

    version = tomllib.loads(Path("versions.toml").read_text())["version"]
    version = tuple(map(int, version.split("-", 1)[0].split(".")))
    kits = list(recent_kits((release for page in json.loads(releases) for release in page), version, args.target))
    if not kits:
        print(f"No published Native ABI v3 kits in the host compatibility window for {args.target}")
        return

    matrix = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "abi-v3-matrix"
    cache = matrix / "releases" / args.target
    cache.mkdir(parents=True, exist_ok=True)
    kept = set()
    for tag, kit in kits:
        archive = verified_kit(args.repo, tag, kit, cache)
        kept.add(archive)
        cross_run(archive, matrix / "current", args.target)
    for archive in cache.glob("*-hya-abi-v3-kit-*.tar.gz"):
        if archive not in kept:
            archive.unlink()


if __name__ == "__main__":
    main()
