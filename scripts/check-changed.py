#!/usr/bin/env python3
"""Run the narrow checks for the components changed against a base ref.

Usage: python3 scripts/check-changed.py [--base main] [--dry-run]

Changed crates get `cargo fmt --check`, `cargo test -p` and `cargo clippy -p`; changed Bun
packages get their typecheck and tests; `proto/hya/v2` regenerates the API.
Direct dependents of a changed public API are not run automatically: list
them with `cargo tree --workspace -i <crate> --depth 1 -e normal,dev --prefix none`.
CI runs the full suite.
"""

import argparse
import os
import subprocess
import sys

BUN = {
    "crates/hya-plugin-bun/adapter": "bun run typecheck && bun test",
    "crates/hya-plugin-claude/adapter": "bun run typecheck && bun test",
    "packages/hya-tui-sdk": "bun run typecheck && bun test",
    "packages/hya-tui": "bun run typecheck && bun test",
    "packages/hya-tui-web": "bun run typecheck && bun test ./test",
}
# Bun packages whose tests run another package's sources, which then need
# that package's dependencies installed (as CI installs them).
BUN_TEST_DEPS = {
    "packages/hya-tui": ["packages/hya-tui-sdk"],
}


def changed(base: str) -> list[str]:
    def git(*args: str) -> list[str]:
        return subprocess.run(["git", *args], check=True, capture_output=True, text=True).stdout.split("\n")

    files = git("diff", "--name-only", f"{base}...HEAD") + git("diff", "--name-only", "HEAD")
    files += git("ls-files", "--others", "--exclude-standard")
    return sorted({f for f in files if f})


def commands(files: list[str]) -> list[tuple[str, str]]:
    out: list[tuple[str, str]] = []
    for pkg, cmd in BUN.items():
        if any(f.startswith(pkg + "/") for f in files):
            deps = "".join(f"(cd {os.path.relpath(d, pkg)} && bun install --frozen-lockfile --network-concurrency=16) && "
                           for d in BUN_TEST_DEPS.get(pkg, []))
            out.append((pkg, f"{deps}bun install --frozen-lockfile --network-concurrency=16 && {cmd}"))
    if any(f.startswith("proto/hya/v2/") for f in files):
        out.append((".", "cargo run -p xtask -- gen-api"))
    if "crates/hya-e2e/matrix.toml" in files:
        out.append((".", "cargo run -p xtask -- matrix-check"))
    crates = sorted({f.split("/")[1] for f in files if f.startswith("crates/") and f.endswith((".rs", ".toml"))
                     and not any(f.startswith(p + "/") for p in BUN)})
    for crate in crates:
        if crate == "hya-e2e":
            out.append((".", "echo 'hya-e2e: run the touched module: cargo test -p hya-e2e --test it <pNN_module>::'"))
            continue
        features = " --all-features" if crate == "xtask" else ""
        out.append((".", f"cargo fmt -p {crate} --check && cargo test -p {crate}{features} && cargo clippy -p {crate} --all-targets{features} -- -D warnings"))
    if any(f.endswith(("Cargo.toml", "Cargo.lock", ".md")) or "/tests/" in f or f.startswith("packages/")
           for f in files):
        out.append((".", "cargo test -p xtask --bin xtask -- repo_rules boundary"))
    return out


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--base", default="main")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()
    failed = 0
    for cwd, cmd in commands(changed(args.base)):
        print(f"[{cwd}] {cmd}", flush=True)
        if not args.dry_run:
            failed |= subprocess.run(cmd, shell=True, cwd=cwd).returncode != 0
    return failed


if __name__ == "__main__":
    sys.exit(main())
