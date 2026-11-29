"""Unit tests for `scripts/hya-build` composable target builder."""

from __future__ import annotations

import pathlib
import subprocess
import sys
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = REPO_ROOT / "scripts" / "hya-build"


def run_hya_build(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


class HyaBuildTests(unittest.TestCase):
    def test_bare_dry_run_builds_only_core_binary(self) -> None:
        res = run_hya_build("--bare", "--dry-run")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("bundles: bare\n", res.stdout)
        self.assertIn("native crates: (none", res.stdout)
        self.assertIn("cargo: cargo build -p hya-backend --bin hya\n", res.stdout)
        self.assertNotIn("--lib", res.stdout)

    def test_single_bundle_and_provider_dry_run(self) -> None:
        res = run_hya_build("--dry-run", "workflow", "provider-openai")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("bundles: provider-openai,workflow\n", res.stdout)
        self.assertIn(
            "cargo: cargo build --lib -p hya-backend --bin hya -p hya-provider-openai -p hya-workflow\n",
            res.stdout,
        )

    def test_presets_skip_static_crates_from_cargo_but_keep_in_launch_hint(self) -> None:
        res = run_hya_build("--dry-run", "--bundles", "workflow,tui,provider-openai")
        self.assertEqual(res.returncode, 0, res.stderr)
        # Static / TUI-only bundles are in the resolved --bundles hint:
        self.assertIn("basic-tui-components", res.stdout)
        self.assertIn("core-agents", res.stdout)
        self.assertIn("core-skills", res.stdout)
        self.assertIn("core-commands", res.stdout)
        # Only native crates are passed to Cargo -p:
        self.assertIn(
            "cargo: cargo build --lib -p hya-backend --bin hya -p hya-provider-openai -p hya-workflow\n",
            res.stdout,
        )
        self.assertNotIn("-p hya-core-agents", res.stdout)
        self.assertNotIn("-p hya-basic-tui-components", res.stdout)

    def test_static_only_preset_builds_zero_native_crates(self) -> None:
        res = run_hya_build("--dry-run", "tui")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("native crates: (none", res.stdout)
        self.assertIn("cargo: cargo build -p hya-backend --bin hya\n", res.stdout)

    def test_all_builds_all_17_native_bundles(self) -> None:
        res = run_hya_build("--all", "--dry-run")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("bundles: full\n", res.stdout)
        cargo_line = next(
            line for line in res.stdout.splitlines() if line.startswith("cargo: ")
        )
        # 1 for hya-backend + 17 native bundle crates = 18 `-p` flags.
        self.assertEqual(cargo_line.count(" -p "), 18, cargo_line)
        for crate in (
            "hya-hashline",
            "hya-coding-extras",
            "hya-multi-agent",
            "hya-agent-channels",
            "hya-network",
            "hya-compaction",
            "hya-plan",
            "hya-goal",
            "hya-loop",
            "hya-workflow",
            "hya-workspace-files",
            "hya-session-title",
            "hya-provider-anthropic",
            "hya-provider-google",
            "hya-provider-openai",
            "hya-provider-grok",
            "hya-direct-shell",
        ):
            self.assertIn(f"-p {crate}", cargo_line)

    def test_negation_and_prerequisite_closure(self) -> None:
        res = run_hya_build("--dry-run", "full,-network,-multi-agent")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("bundles: full,-multi-agent,-network\n", res.stdout)
        self.assertNotIn("-p hya-network", res.stdout)
        self.assertNotIn("-p hya-multi-agent", res.stdout)
        self.assertIn("-p hya-workflow", res.stdout)

        # `session-title` pulls in static prerequisite `core-agents`.
        title = run_hya_build("--dry-run", "session-title")
        self.assertEqual(title.returncode, 0, title.stderr)
        self.assertIn("core-agents", title.stdout)
        self.assertIn("-p hya-session-title", title.stdout)

    def test_profile_print_env_and_run_forwarding(self) -> None:
        env_res = run_hya_build("--dry-run", "--print-env", "workflow,tui")
        self.assertEqual(env_res.returncode, 0, env_res.stderr)
        self.assertTrue(
            env_res.stdout.strip().startswith("export HYA_BUILTIN_BUNDLES="),
            env_res.stdout,
        )

        run_res = run_hya_build(
            "--dry-run",
            "--profile",
            "dev-full",
            "workflow",
            "--run",
            "--",
            "--model",
            "hya/offline",
            "exec",
            "hi",
        )
        self.assertEqual(run_res.returncode, 0, run_res.stderr)
        self.assertIn("--profile dev-full", run_res.stdout)
        self.assertIn("/target/dev-full/hya --bundles workflow --model hya/offline exec hi", run_res.stdout)

        rel_res = run_hya_build("--dry-run", "--release", "--bare", "--run", "--", "exec", "ok")
        self.assertEqual(rel_res.returncode, 0, rel_res.stderr)
        self.assertIn("cargo build --release -p hya-backend --bin hya", rel_res.stdout)
        self.assertIn("/target/release/hya --bundles bare exec ok", rel_res.stdout)

    def test_unknown_bundle_and_invalid_combinations_fail_cleanly(self) -> None:
        bad = run_hya_build("--dry-run", "nonexistent-bundle")
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("unknown bundle or preset", bad.stderr)
        self.assertIn("workflow", bad.stderr)
        self.assertIn("providers", bad.stderr)

        conflict = run_hya_build("--dry-run", "--bare", "workflow")
        self.assertNotEqual(conflict.returncode, 0)

        missing = run_hya_build("--dry-run")
        self.assertNotEqual(missing.returncode, 0)


if __name__ == "__main__":
    unittest.main()
