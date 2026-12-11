#!/usr/bin/env python3
"""Unit tests for `.github/scripts/ci_changes.py`."""

from __future__ import annotations

import base64
import hashlib
import http.server
import importlib.util
import io
import json
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import threading
import time
import tomllib
import unittest
import urllib.parse
import zipfile
from typing import Any
from unittest import mock

try:
    import yaml
except ImportError:  # pragma: no cover
    yaml = None

from check_repo_text import package_ring_violations
from check_web import collect_ids, iter_html_refs
from ci_changes import (
    ALL_SCOPES,
    ScopeResult,
    classify_paths,
    compute_rust_inputs_hash,
    main as ci_changes_main,
    resolve_head_sha,
)
import release_ci


class ClassifyPathsTests(unittest.TestCase):
    def test_scope_result_derived_properties(self) -> None:
        self.assertEqual(
            ScopeResult().as_dict(),
            {"rust": False, "frontend": False, "build_bin": False, "tui": False, "docs": False, "abi_v3": False},
        )
        for res, build_bin, tui in [
            (ScopeResult(docs=True), False, False),
            (ScopeResult(frontend=True), True, True),
            (ScopeResult(rust=True), True, True),
            (ALL_SCOPES, True, True),
        ]:
            with self.subTest(res=res):
                self.assertEqual(res.build_bin, build_bin)
                self.assertEqual(res.tui, tui)

    def test_classify_paths_table(self) -> None:
        exact_cases: list[tuple[list[str], ScopeResult]] = [
            (["public/index.html", "public/style.css", "public/assets/hya-logo.png"], ScopeResult(docs=True)),
            (["docs/guide/workflows.md", "docs/site/astro.config.mjs"], ScopeResult(docs=True)),
            (["docs/extend/native-abi-compatibility.md"], ScopeResult(docs=True)),
            (["public/index.html", "docs/README.md"], ScopeResult(docs=True)),
            ([".github/workflows/docs.yml"], ScopeResult(docs=True)),
            ([".github/scripts/check_web.py"], ScopeResult(docs=True)),
            (
                ["README.md", "AGENTS.md", ".agents/spec/index.md", ".planning/note.md", ".github/workflows/install-smoke.yml"],
                ScopeResult(),
            ),
            (
                [
                    "packages/hya-tui/src/app.tsx",
                    "packages/hya-tui/package.json",
                    "packages/hya-tui-web/src/main.ts",
                    "packages/hya-tui-web/package.json",
                    "packages/hya-tui-sdk/src/main.ts",
                    "packages/hya-tui-sdk/package.json",
                ],
                ScopeResult(frontend=True),
            ),
            (["crates/hya-e2e/src/lib.rs", "crates/xtask/src/main.rs"], ScopeResult(rust=True)),
            (["crates/hya-store/src/store/mod.rs"], ScopeResult(rust=True)),
            (["crates/hya-engine/src/engine/mod.rs"], ScopeResult(rust=True)),
            (["crates/hya-tools/src/provider/anthropic.rs"], ScopeResult(rust=True)),
            (["crates/hya-backend/src/main.rs"], ScopeResult(rust=True)),
            (["crates/hya-tools/src/code_mode/mod.rs"], ScopeResult(rust=True)),
            (["CHANGELOG.md"], ScopeResult(rust=True)),
            (["proto/hya/v2/session.proto"], ScopeResult(rust=True, frontend=True, docs=True)),
            (["proto/hya/v1/session.proto"], ScopeResult(rust=True, frontend=True, docs=True)),
            (["proto/hya/native/v3/host.proto"], ScopeResult(rust=True, frontend=True, abi_v3=True)),
            (["crates/hya-native-v3-wire/include/hya_bundle.h"], ScopeResult(rust=True, frontend=True, abi_v3=True)),
            (["docs/protocol/openapi.json"], ScopeResult(rust=True, docs=True)),
            (["public/schema/v3/config.json"], ScopeResult(rust=True, docs=True)),
            ([".cargo/config.toml"], ScopeResult(rust=True, abi_v3=True)),
            ([".github/workflows/ci.yml"], ALL_SCOPES),
            (["packages/hya-new-client/package.json"], ScopeResult(rust=True, frontend=True)),
            (["new-crate/src/lib.rs"], ScopeResult(rust=True, frontend=True)),
        ]
        for paths, expected in exact_cases:
            with self.subTest(paths=paths):
                self.assertEqual(classify_paths(paths), expected)

        for contract_path in [
            "crates/hya-backend/src/server/v2/session.rs",
            "crates/hya-api/src/lib.rs",
            "crates/hya-native-v3-wire/src/domain/event.rs",
            "crates/hya-backend/src/frontend.rs",
            "crates/hya-tools/src/plugin/messages.rs",
            "crates/hya-tools/src/tool/permission/mod.rs",
            "crates/hya-backend/tests/fixtures/plugin/hook-wire.json",
            "crates/hya-plugin-bun/adapter/src/main.ts",
            "crates/hya-plugin-claude/adapter/src/main.ts",
            "versions.toml",
            "packages/hya-tui/frontend-version.ts",
            "packages/hya-tui/src/operations.json",
        ]:
            with self.subTest(contract_path=contract_path):
                res = classify_paths([contract_path])
                self.assertTrue(res.rust and res.frontend and res.build_bin and res.tui)

        for abi_path in [
            "crates/hya-abi-v3-conformance/src/bin/hya-abi-v3-conformance.rs",
            "crates/hya-abi-v3-conformance/tests/it/main.rs",
            "crates/hya-engine/src/tool_loader/v3/conduit/abi.rs",
            "crates/hya-bundle-sdk/src/test_host/conduits.rs",
            "crates/hya-native-v3-wire/src/ffi.rs",
            "crates/hya-backend/src/app/native_v3.rs",
            "crates/hya-store/src/bundle/native_v3.rs",
            ".github/scripts/abi-v3-matrix.sh",
            ".github/scripts/abi-v3-release-matrix.py",
            ".github/scripts/release_ci.py",
            ".github/workflows/release.yml",
            ".github/actions/setup-rust/action.yml",
            "crates/xtask/src/package_abi_v3_sdk.rs",
            "Cargo.lock",
            "rust-toolchain.toml",
        ]:
            with self.subTest(abi_path=abi_path):
                self.assertTrue(classify_paths([abi_path]).abi_v3)

        self.assertEqual(
            classify_paths([".github/scripts/release_ci.py"]),
            classify_paths([".github/workflows/release.yml"]),
        )
        self.assertEqual(
            classify_paths([".github/scripts/release_ci.py"]),
            ScopeResult(abi_v3=True),
        )


class HeadShaFallbackTests(unittest.TestCase):
    def test_resolve_head_sha_and_push_fallback_outputs(self) -> None:
        self.assertEqual(resolve_head_sha({"PR_HEAD_SHA": "", "GITHUB_SHA": "abc123"}), "abc123")
        self.assertEqual(resolve_head_sha({"PR_HEAD_SHA": "prhead999", "GITHUB_SHA": "abc123"}), "prhead999")
        self.assertEqual(resolve_head_sha({"GITHUB_SHA": "abc123"}), "abc123")

        with tempfile.TemporaryDirectory() as tmp:
            out_file = pathlib.Path(tmp) / "github_output.txt"
            env = {
                "GITHUB_EVENT_NAME": "push",
                "PR_BASE_SHA": "",
                "PR_HEAD_SHA": "",
                "GITHUB_SHA": "headsha456",
                "PUSH_BEFORE_SHA": "beforesha123",
                "GITHUB_OUTPUT": str(out_file),
            }
            with (
                mock.patch.dict(os.environ, env, clear=True),
                mock.patch("ci_changes.compute_rust_inputs_hash", return_value="a" * 32),
                mock.patch("ci_changes.collect_changed_files", return_value=(["docs/page.md"], "push diff")) as collect_mock,
            ):
                rc = ci_changes_main([])

            self.assertEqual(rc, 0)
            collect_mock.assert_called_once_with("push", "", "headsha456", "beforesha123")
            outputs = dict(
                line.split("=", 1)
                for line in out_file.read_text(encoding="utf-8").splitlines()
                if "=" in line
            )
            self.assertEqual(
                outputs,
                {
                    "rust": "false",
                    "frontend": "false",
                    "build_bin": "false",
                    "tui": "false",
                    "docs": "true",
                    "abi_v3": "false",
                    "rust_hash": "a" * 32,
                },
            )


class RustInputsHashTests(unittest.TestCase):
    def test_hash_invalidates_on_cargo_config_workflow_recipe_and_env_but_not_frontend(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp) / "repo"
            repo.mkdir()

            def git(*args: str) -> str:
                return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()

            git("init", "-b", "main")
            git("config", "user.email", "ci@example.com")
            git("config", "user.name", "CI")

            (repo / ".cargo").mkdir(parents=True)
            (repo / ".cargo/config.toml").write_text("[alias]\n", encoding="utf-8")
            (repo / ".github/workflows").mkdir(parents=True)
            (repo / ".github/workflows/ci.yml").write_text("env:\n  RUSTFLAGS: '-D warnings'\n", encoding="utf-8")
            (repo / ".github/actions/setup-rust").mkdir(parents=True)
            (repo / ".github/actions/setup-rust/action.yml").write_text("name: setup-rust\n", encoding="utf-8")
            (repo / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            (repo / "packages/hya-tui/src").mkdir(parents=True)
            (repo / "packages/hya-tui/src/app.tsx").write_text("export const v = 1;\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "chore: init")

            base_env = {
                "RUSTFLAGS": "-D warnings",
                "CARGO_PROFILE_DEV_DEBUG": "0",
                "CARGO_PROFILE_TEST_DEBUG": "0",
            }
            orig_cwd = os.getcwd()
            try:
                os.chdir(repo)
                h_base = compute_rust_inputs_hash(base_env)
                self.assertEqual(len(h_base), 32)

                # Changing RUSTFLAGS env changes hash even before file edits.
                h_env = compute_rust_inputs_hash({**base_env, "RUSTFLAGS": "-D warnings -C target-cpu=native"})
                self.assertNotEqual(h_env, h_base)

                # Changing CARGO_PROFILE_DEV_DEBUG env changes hash.
                h_dbg = compute_rust_inputs_hash({**base_env, "CARGO_PROFILE_DEV_DEBUG": "1"})
                self.assertNotEqual(h_dbg, h_base)

                # Changing .cargo/config.toml changes hash.
                (repo / ".cargo/config.toml").write_text(
                    '[target.x86_64-unknown-linux-gnu]\nrustflags = ["-C", "link-arg=-Wl,--compress-debug-sections=zlib"]\n',
                    encoding="utf-8",
                )
                git("add", ".cargo/config.toml")
                git("commit", "-m", "build: update cargo config")
                h_cargo = compute_rust_inputs_hash(base_env)
                self.assertNotEqual(h_cargo, h_base)

                # Changing .github/workflows/ci.yml build recipe changes hash.
                (repo / ".github/workflows/ci.yml").write_text("env:\n  RUSTFLAGS: '-D warnings -C opt-level=1'\n", encoding="utf-8")
                git("add", ".github/workflows/ci.yml")
                git("commit", "-m", "ci: tweak rustflags")
                h_workflow = compute_rust_inputs_hash(base_env)
                self.assertNotEqual(h_workflow, h_cargo)

                # Changing .github/actions/setup-rust/action.yml changes hash.
                (repo / ".github/actions/setup-rust/action.yml").write_text("name: setup-rust\n# v2\n", encoding="utf-8")
                git("add", ".github/actions/setup-rust/action.yml")
                git("commit", "-m", "ci: update setup-rust")
                h_action = compute_rust_inputs_hash(base_env)
                self.assertNotEqual(h_action, h_workflow)

                # Subsequent frontend-only PR preserves the post-recipe hash (never restores pre-recipe key).
                (repo / "packages/hya-tui/src/app.tsx").write_text("export const v = 2;\n", encoding="utf-8")
                git("add", "packages/hya-tui/src/app.tsx")
                git("commit", "-m", "feat(tui): edit app")
                h_frontend = compute_rust_inputs_hash(base_env)
                self.assertEqual(h_frontend, h_action)
                self.assertNotEqual(h_frontend, h_base)
            finally:
                os.chdir(orig_cwd)


class CiGateScriptTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        ci_yml = (pathlib.Path(__file__).resolve().parents[1] / "workflows/ci.yml").read_text(encoding="utf-8")
        match = re.search(r"python3 - <<'PY'\n(.*?)\n[ \t]+PY\b", ci_yml, re.S)
        assert match is not None, "could not locate inline ci-gate Python script in .github/workflows/ci.yml"
        cls.gate_script = textwrap.dedent(match.group(1))

    def run_gate(self, needs: dict[str, object]) -> subprocess.CompletedProcess[str]:
        env = {**os.environ, "NEEDS_JSON": json.dumps(needs)}
        return subprocess.run(
            [sys.executable, "-c", self.gate_script],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    @staticmethod
    def make_needs(
        *,
        rust: str = "false",
        frontend: str = "false",
        build_bin: str = "false",
        tui: str = "false",
        docs: str = "false",
        abi_v3: str = "false",
        results: dict[str, str] | None = None,
        build_bin_outputs: dict[str, str] | None = None,
        drop_outputs: tuple[str, ...] = (),
    ) -> dict[str, object]:
        outputs = {
            "rust": rust,
            "frontend": frontend,
            "build_bin": build_bin,
            "tui": tui,
            "docs": docs,
            "abi_v3": abi_v3,
        }
        for key in drop_outputs:
            outputs.pop(key, None)
        res = {
            "changes": "success",
            "darwin-lint": "skipped",
            "build-bin": "skipped",
            "frontend": "skipped",
            "tui": "skipped",
            "docs": "skipped",
            **(results or {}),
        }
        payload: dict[str, object] = {
            name: {"result": result, "outputs": {}} for name, result in res.items()
        }
        payload["changes"] = {"result": res["changes"], "outputs": outputs}
        if build_bin_outputs is not None:
            payload["build-bin"] = {"result": res["build-bin"], "outputs": build_bin_outputs}
        return payload

    def test_accepts_valid_rust_frontend_docs_and_metadocs_paths(self) -> None:
        # Rust-only path: darwin-lint + build-bin (single-pass lint + tests + co-located PTY success), standalone tui skipped.
        rust_needs = self.make_needs(
            rust="true",
            build_bin="true",
            tui="true",
            results={"darwin-lint": "success", "build-bin": "success"},
            build_bin_outputs={"pty_outcome": "success"},
        )
        res = self.run_gate(rust_needs)
        self.assertEqual(res.returncode, 0, res.stderr)

        # Frontend-only path: frontend + build-bin + standalone tui succeed.
        fe_needs = self.make_needs(
            frontend="true",
            build_bin="true",
            tui="true",
            results={"frontend": "success", "build-bin": "success", "tui": "success"},
            build_bin_outputs={"pty_outcome": "skipped"},
        )
        res = self.run_gate(fe_needs)
        self.assertEqual(res.returncode, 0, res.stderr)

        # Docs-only path: docs succeeds, code jobs skipped.
        docs_needs = self.make_needs(docs="true", results={"docs": "success"})
        res = self.run_gate(docs_needs)
        self.assertEqual(res.returncode, 0, res.stderr)

        # Meta-docs path: all downstream jobs skipped.
        meta_needs = self.make_needs()
        res = self.run_gate(meta_needs)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_rejects_missing_or_invalid_changes_outputs(self) -> None:
        missing = self.make_needs(drop_outputs=("rust",))
        res = self.run_gate(missing)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("missing or non-boolean", res.stderr)

        empty = self.make_needs(tui="")
        res = self.run_gate(empty)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("missing or non-boolean", res.stderr)

    def test_rejects_inconsistent_scope_outputs(self) -> None:
        bad_scope = self.make_needs(
            rust="true",
            build_bin="true",
            tui="false",
            results={"darwin-lint": "success", "build-bin": "success"},
        )
        res = self.run_gate(bad_scope)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("inconsistent", res.stderr)

    def test_rejects_skipped_required_jobs_and_skipped_colocated_pty(self) -> None:
        # Rust path with build-bin unexpectedly skipped.
        skipped_build = self.make_needs(
            rust="true",
            build_bin="true",
            tui="true",
            results={"darwin-lint": "success", "build-bin": "skipped"},
        )
        res = self.run_gate(skipped_build)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("build-bin", res.stderr)

        # Rust path where build-bin succeeded but co-located PTY step was skipped.
        skipped_pty = self.make_needs(
            rust="true",
            build_bin="true",
            tui="true",
            results={"darwin-lint": "success", "build-bin": "success"},
            build_bin_outputs={"pty_outcome": "skipped"},
        )
        res = self.run_gate(skipped_pty)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("co-located PTY", res.stderr)

        # Frontend-only path where standalone tui was skipped.
        skipped_tui = self.make_needs(
            frontend="true",
            build_bin="true",
            tui="true",
            results={"frontend": "success", "build-bin": "success", "tui": "skipped"},
        )
        res = self.run_gate(skipped_tui)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("tui", res.stderr)

        # Unexpected extra skipped job in needs is rejected.
        extra_skipped = self.make_needs()
        extra_skipped["mystery-job"] = {"result": "skipped", "outputs": {}}
        res = self.run_gate(extra_skipped)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("mystery-job", res.stderr)


class PackageRingCheckTests(unittest.TestCase):
    def test_repo_packages_pass_ring_check(self) -> None:
        self.assertEqual(package_ring_violations(), [])

    def test_unmapped_package_and_forbidden_dep_are_flagged(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / "crates/xtask").mkdir(parents=True)
            (root / "crates/xtask/boundary.toml").write_text(
                '[rings]\n'
                'r0 = []\nr1 = []\nr2 = []\n'
                'entry = ["crates/hya-backend"]\n'
                'clients = ["packages/hya-tui"]\n'
                'bundle_sdk = []\nrepo_tooling = []\n',
                encoding="utf-8",
            )
            (root / "crates/hya-backend").mkdir(parents=True)
            (root / "packages/hya-tui").mkdir(parents=True)
            (root / "packages/hya-tui/package.json").write_text(
                '{"name": "@hya/tui", "dependencies": {"bad": "file:../../crates/hya-backend"}}',
                encoding="utf-8",
            )
            (root / "packages/unmapped-pkg").mkdir(parents=True)
            problems = package_ring_violations(root)
            self.assertTrue(any("unmapped-pkg" in p for p in problems), problems)
            self.assertTrue(any("may not depend on bad" in p for p in problems), problems)


class CheckWebHelpersTests(unittest.TestCase):
    def test_collect_ids_ignores_inert_templates_and_comments(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            page = pathlib.Path(tmp) / "index.html"
            page.write_text(
                '<section id="live"></section>'
                '<!-- <div id="commented"></div> -->'
                '<template class="section-media"><div id="inside-tpl"></div></template>',
                encoding="utf-8",
            )
            self.assertEqual(collect_ids(page), {"live"})

    def test_iter_html_refs_includes_template_assets_and_srcset(self) -> None:
        html = (
            '<a href="#live"></a>'
            '<template><img src="assets/a.webp" srcset="assets/a-1x.webp 1x, assets/a-2x.webp 2x"></template>'
        )
        self.assertEqual(
            iter_html_refs(html),
            ["#live", "assets/a.webp", "assets/a-1x.webp", "assets/a-2x.webp"],
        )


REPO = pathlib.Path(__file__).resolve().parents[2]


def repo_text(rel: str) -> str:
    return (REPO / rel).read_text(encoding="utf-8")


def job_block(workflow: str, job: str) -> str:
    match = re.search(rf"(?m)^  {re.escape(job)}:\n((?:(?:    .*)?\n)*)", workflow)
    assert match is not None, f"job {job} not found"
    return match.group(1)


class WorkflowTests(unittest.TestCase):
    def test_release_calls_install_smoke_after_publishing(self) -> None:
        # install-smoke.yml remains a standalone workflow_call/workflow_dispatch
        # verification workflow without a `release:` trigger, and release.yml
        # does not block on it.
        smoke = repo_text(".github/workflows/install-smoke.yml")
        self.assertRegex(smoke, r"(?m)^  workflow_call:$")
        self.assertRegex(smoke, r"(?m)^  workflow_dispatch:$")
        self.assertNotRegex(smoke, r"(?m)^  release:")
        # Release archives ship no bundles; the profile lands in the registry.
        self.assertIn('test ! -d "$prefix/bundles"', smoke)
        self.assertIn("runner: macos-26\n", smoke)
        self.assertNotIn("CI_MAC_RUNNER", smoke)
        release = repo_text(".github/workflows/release.yml")
        self.assertNotRegex(release, r"(?m)^  install-smoke:$")
        self.assertNotIn("uses: ./.github/workflows/install-smoke.yml", release)

    def test_release_build_requires_tag_on_main_with_green_ci_gate(self) -> None:
        release = repo_text(".github/workflows/release.yml")
        fast_release = job_block(release, "fast-release")
        self.assertIn("      checks: read\n", fast_release)
        self.assertIn("      contents: write\n", fast_release)
        self.assertIn("      actions: read\n", fast_release)
        self.assertIn("      id-token: write\n", fast_release)
        self.assertIn("    runs-on: ubuntu-22.04\n", fast_release)
        self.assertIn("    environment: release\n", fast_release)
        # Finding 5: inline tag/main/ci-gate guard is Step 1 BEFORE any release_ci.py fetch/exec.
        gate_step = fast_release.split("- name: Validate release tag and main ci-gate\n", 1)[1].split("\n      - ", 1)[0]
        self.assertNotIn("release_ci.py", gate_step)
        self.assertIn("compare/{sha}...main", gate_step)
        self.assertIn("actions/workflows/ci.yml/runs", gate_step)
        self.assertIn("check_name=ci-gate", gate_step)
        self.assertLess(
            fast_release.index("- name: Validate release tag and main ci-gate"),
            fast_release.index("contents/.github/scripts/release_ci.py?ref=$GITHUB_SHA"),
            "inline tag/main/ci-gate step must execute BEFORE downloading release_ci.py",
        )
        validate = fast_release.split("- name: Validate release metadata\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("contents/.github/scripts/release_ci.py?ref=$GITHUB_SHA", validate)
        self.assertIn('python3 "$RUNNER_TEMP/release_ci.py" validate', validate)
        release_script = repo_text(".github/scripts/release_ci.py")
        self.assertIn("compare/{sha}...main", release_script)
        self.assertIn("check_name=ci-gate", release_script)

        # Fallback tag build and fallback publish are strictly gated on fast-release
        # succeeding (meaning tag/main/ci-gate/version checks passed) with published=false
        # (and await-donor outside release-publish when an active donor exists),
        # AND fallback-release independently enforces the inline Step 1 gate before fetching release_ci.py.
        await_donor = job_block(release, "await-donor")
        self.assertIn("needs: [fast-release]\n", await_donor)
        self.assertIn("needs.fast-release.outputs.active_donor == 'true'", await_donor)
        self.assertNotIn("concurrency:", await_donor)
        build = job_block(release, "build")
        self.assertIn("needs: [fast-release, await-donor, plan]\n", build)
        self.assertIn("needs.fast-release.result == 'success'", build)
        self.assertIn("needs.fast-release.outputs.published == 'false'", build)
        fallback = job_block(release, "fallback-release")
        self.assertIn("needs: [fast-release, await-donor, build]\n", fallback)
        self.assertIn("needs.fast-release.result == 'success'", fallback)
        self.assertIn("needs.fast-release.outputs.published == 'false'", fallback)
        self.assertIn("needs.build.result == 'success'", fallback)
        self.assertIn("      actions: read\n", fallback)
        self.assertLess(
            fallback.index("- name: Validate release tag and main ci-gate"),
            fallback.index("contents/.github/scripts/release_ci.py?ref=$GITHUB_SHA"),
            "fallback-release inline gate must execute BEFORE downloading release_ci.py",
        )

    def test_all_workflow_run_steps_under_10000_chars(self) -> None:
        """Finding 1: every `run:` step across all workflows must stay well under GitHub's 21,000-char limit."""
        if yaml is None:
            self.skipTest("PyYAML not installed")
        checked = 0
        for wf_path in sorted(REPO.glob(".github/workflows/*.yml")):
            doc = yaml.safe_load(wf_path.read_text(encoding="utf-8"))
            for job_name, job in (doc.get("jobs") or {}).items():
                for idx, step in enumerate(job.get("steps") or []):
                    run_block = step.get("run")
                    if run_block is None:
                        continue
                    checked += 1
                    self.assertLess(
                        len(run_block),
                        10000,
                        f"{wf_path.name}:{job_name}:step[{idx}] ({step.get('name', '')}) has "
                        f"{len(run_block)} chars (must be < 10,000)",
                    )
        self.assertGreater(checked, 10)

    def test_release_and_install_smoke_yaml_and_architecture(self) -> None:
        if yaml is None:
            self.skipTest("PyYAML not installed")
        release_text = repo_text(".github/workflows/release.yml")
        smoke_text = repo_text(".github/workflows/install-smoke.yml")
        release_doc = yaml.safe_load(release_text)
        smoke_doc = yaml.safe_load(smoke_text)

        # Shared release_ci.py must remain Python 3.10 compatible (no tomllib).
        release_script_src = repo_text(".github/scripts/release_ci.py")
        self.assertNotIn("import tomllib", release_script_src)
        compile(release_script_src, ".github/scripts/release_ci.py", "exec")

        # Triggers & workflow-level concurrency
        triggers = release_doc[True]
        self.assertIn("v[0-9]*.[0-9]*.[0-9]*", triggers["push"]["tags"])
        self.assertEqual(triggers["push"]["branches"], ["main"])
        self.assertNotIn("paths", triggers["push"])
        self.assertEqual(triggers["pull_request"]["branches"], ["main"])
        self.assertEqual(
            triggers["pull_request"]["types"],
            ["opened", "synchronize", "reopened", "labeled"],
        )
        self.assertIn("schedule", triggers)
        self.assertIn("workflow_dispatch", triggers)
        self.assertEqual(
            release_doc["concurrency"]["group"],
            "release-${{ github.event_name == 'schedule' && 'schedule' || github.ref }}",
        )
        self.assertEqual(
            release_doc["concurrency"]["cancel-in-progress"],
            "${{ github.ref_type != 'tag' }}",
        )
        self.assertNotIn(
            "queue",
            release_doc["concurrency"],
            "workflow-level concurrency must not set queue: max alongside cancel-in-progress on non-tag runs",
        )

        # Jobs & fast-release invariants (Round-6: fast-release passes --max-wait-seconds 0 so it never
        # polls while holding release-publish; unserialized await-donor handles 900s polling outside
        # release-publish; inline Step 1 gate < 6,500 chars before release_ci.py fetch; 0 asset DELETEs)
        jobs = release_doc["jobs"]
        self.assertEqual(list(jobs.keys()), ["fast-release", "await-donor", "plan", "build", "fallback-release"])
        fast = jobs["fast-release"]
        self.assertEqual(fast["if"], "github.ref_type == 'tag'")
        expected_pub_concurrency = {
            "group": "release-publish",
            "cancel-in-progress": False,
            "queue": "max",
        }
        self.assertEqual(fast["concurrency"], expected_pub_concurrency)
        self.assertEqual(set(fast["outputs"].keys()), {"published", "active_donor"})
        self.assertEqual(fast["steps"][0]["name"], "Validate release tag and main ci-gate")
        self.assertLess(len(fast["steps"][0]["run"]), 6500)
        self.assertNotIn("release_ci.py", fast["steps"][0]["run"])
        # Round-4/5/6 invariants: never call DELETE on assets, never delete sibling drafts.
        self.assertNotIn("delete_owned_assets", release_script_src)
        self.assertNotIn("_cleanup_sibling_drafts", release_script_src)
        self.assertNotRegex(release_script_src, r'request\(\s*"DELETE",\s*f?"releases/assets/')
        delete_calls = re.findall(r'request\(\s*"DELETE"\s*,\s*([^,\)]+)', release_script_src)
        self.assertEqual(delete_calls, ['f"releases/{my_draft_id}"'])
        self.assertEqual(fast["runs-on"], "ubuntu-22.04")
        self.assertEqual(fast["environment"], "release")
        self.assertNotIn("needs", fast)
        fast_uses = [step["uses"] for step in fast["steps"] if "uses" in step]
        self.assertEqual(fast_uses, ["sigstore/cosign-installer@881c63bd87e38389154debd8331404ce7ca8a3ab"])
        self.assertNotIn("actions/attest-build-provenance", release_text)
        self.assertNotIn("gh release ", release_text)
        fast_pub_run = next(s["run"] for s in fast["steps"] if s.get("id") == "publish")
        self.assertIn("check-existing --marker", fast_pub_run)
        self.assertIn("donor-acquire \"$donor_ready\" --max-wait-seconds 0", fast_pub_run)
        self.assertIn("cosign signing-config create --with-default-rekor-v2", fast_pub_run)
        self.assertIn("cosign initialize", fast_pub_run)
        self.assertIn("cosign_init_pid=$!", fast_pub_run)
        self.assertIn('wait "$cosign_init_pid"', fast_pub_run)
        self.assertLess(
            fast_pub_run.index("cosign_init_pid=$!"),
            fast_pub_run.index("donor-acquire"),
            "Cosign init must start in background before donor-acquire",
        )

        # Round-6 Finding 2: await-donor polls up to 900s OUTSIDE release-publish concurrency!
        await_job = jobs["await-donor"]
        self.assertNotIn("concurrency", await_job)
        self.assertNotIn("environment", await_job)
        self.assertEqual(await_job["runs-on"], "ubuntu-22.04")
        self.assertEqual(await_job["needs"], ["fast-release"])
        self.assertEqual(
            await_job["permissions"],
            {"contents": "read", "actions": "read", "pull-requests": "read"},
        )
        self.assertEqual(set(await_job["outputs"].keys()), {"donor_ready"})
        self.assertIn("!cancelled()", await_job["if"])
        self.assertIn("needs.fast-release.outputs.active_donor == 'true'", await_job["if"])
        self.assertIn("--max-wait-seconds 900", await_job["steps"][0]["run"])

        # plan restricts pull_request to same-repo PRs targeting main and labelled `release`.
        plan = jobs["plan"]
        self.assertNotIn("concurrency", plan)
        self.assertIn("github.event.pull_request.head.repo.full_name == github.repository", plan["if"])
        self.assertIn("github.event.pull_request.base.ref == 'main'", plan["if"])
        self.assertIn("contains(github.event.pull_request.labels.*.name, 'release')", plan["if"])
        self.assertEqual(set(plan["outputs"].keys()), {"mode", "version"})
        self.assertIn("contents/.github/scripts/release_ci.py?ref=$CHECK_SHA", plan["steps"][0]["run"])

        # build checks out pull_request.head.sha when triggered by pull_request,
        # exposes explicit Mode prebuild step, restores baseline ARM64 lld flags,
        # normalizes mtimes + uses deterministic-tar, uploads build-provenance-*.json,
        # and guards always() with !cancelled().
        build = jobs["build"]
        self.assertNotIn("concurrency", build)
        self.assertIn("!cancelled()", build["if"])
        mode_step = next(s for s in build["steps"] if s.get("name") == "Mode prebuild")
        self.assertEqual(mode_step["if"], "steps.mode.outputs.package_mode == 'true'")
        checkout_step = next(s for s in build["steps"] if str(s.get("uses", "")).startswith("actions/checkout@"))
        self.assertEqual(checkout_step["with"]["ref"], "${{ github.event.pull_request.head.sha || github.sha }}")
        self.assertTrue(any(s.get("uses") == "./.github/actions/setup-rust" for s in build["steps"]))
        flags_step = next(s for s in build["steps"] if s.get("name") == "Configure release build flags")
        arm_section = flags_step["run"].split("aarch64-unknown-linux-gnu)", 1)[1].split("aarch64-apple-darwin)", 1)[0]
        self.assertIn("sudo apt-get install -y lld", arm_section)
        self.assertIn("-C link-arg=-fuse-ld=lld -C link-arg=-Wl,--icf=all", arm_section)
        self.assertNotIn("gcc_ld_dir", arm_section)
        self.assertNotIn("-B${gcc_ld_dir}", arm_section)
        pkg_step = next(s for s in build["steps"] if s.get("name") == "Package and verify release assets")
        self.assertIn('TZ=UTC find "dist/$package_dir" -exec touch -h -t 198001010000.00 {} +', pkg_step["run"])
        self.assertIn("release_ci.py deterministic-tar", pkg_step["run"])
        self.assertIn("release_ci.py build-provenance", pkg_step["run"])
        upload_step = next(s for s in build["steps"] if str(s.get("uses", "")).startswith("actions/upload-artifact@"))
        self.assertEqual(upload_step["with"]["retention-days"], 14)
        self.assertIn("dist/build-provenance-*.json", upload_step["with"]["path"])

        # fallback-release serializes via release-publish concurrency with queue: max,
        # runs inline Step 1 gate (< 6,500 chars), supports both build artifacts and awaited donor,
        # signs on ubuntu-22.04, and guards always() with !cancelled().
        fallback = jobs["fallback-release"]
        self.assertIn("!cancelled()", fallback["if"])
        self.assertEqual(fallback["needs"], ["fast-release", "await-donor", "build"])
        self.assertEqual(fallback["concurrency"], expected_pub_concurrency)
        self.assertEqual(fallback["steps"][0]["name"], "Validate release tag and main ci-gate")
        self.assertEqual(fallback["steps"][0]["run"], fast["steps"][0]["run"])
        self.assertEqual(fallback["runs-on"], "ubuntu-22.04")
        self.assertEqual(fallback["environment"], "release")
        self.assertEqual(
            fallback["permissions"],
            {
                "contents": "write",
                "checks": "read",
                "actions": "read",
                "pull-requests": "read",
                "id-token": "write",
            },
        )
        dl_step = next(s for s in fallback["steps"] if str(s.get("uses", "")).startswith("actions/download-artifact@"))
        self.assertEqual(dl_step["if"], "needs.build.result == 'success'")
        fb_pub_run = next(s["run"] for s in fallback["steps"] if s.get("name") == "Assemble, sign, and publish release")
        self.assertIn("donor-acquire \"$donor_ready\" --max-wait-seconds 0", fb_pub_run)

        # Exhaustive truth-table verification of tag-run `if:` routing across await-donor / build / fallback-release.
        def eval_expr(expr: str, ctx: dict[str, Any]) -> bool:
            py = expr.replace("&&", " and ").replace("||", " or ")
            py = re.sub(r"!(?!=)", " not ", py)
            py = re.sub(r"needs\.([a-z-]+)\.outputs\.([a-z_]+)", lambda m: f"ctx['needs']['{m.group(1)}']['outputs'].get('{m.group(2)}', '')", py)
            py = re.sub(r"needs\.([a-z-]+)\.result", lambda m: f"ctx['needs']['{m.group(1)}']['result']", py)
            py = py.replace("github.ref_type", "ctx['ref_type']")
            return bool(eval(py, {"__builtins__": {}, "always": lambda: True, "cancelled": lambda: ctx["cancelled"]}, {"ctx": ctx}))

        # (a) fast-release published immediately -> await-donor, build, fallback-release all skipped.
        base_ctx = {
            "ref_type": "tag",
            "cancelled": False,
            "needs": {
                "fast-release": {"result": "success", "outputs": {"published": "true", "active_donor": "false"}},
                "await-donor": {"result": "skipped", "outputs": {}},
                "plan": {"result": "skipped", "outputs": {}},
                "build": {"result": "skipped", "outputs": {}},
            },
        }
        self.assertFalse(eval_expr(await_job["if"], base_ctx))
        self.assertFalse(eval_expr(build["if"], base_ctx))
        self.assertFalse(eval_expr(fallback["if"], base_ctx))

        # (b) fast-release miss + active_donor=false -> await-donor skipped, build runs, then fallback-release runs.
        ctx_no_active = {
            **base_ctx,
            "needs": {
                **base_ctx["needs"],
                "fast-release": {"result": "success", "outputs": {"published": "false", "active_donor": "false"}},
            },
        }
        self.assertFalse(eval_expr(await_job["if"], ctx_no_active))
        self.assertTrue(eval_expr(build["if"], ctx_no_active))
        self.assertFalse(eval_expr(fallback["if"], ctx_no_active))
        ctx_no_active_built = {**ctx_no_active, "needs": {**ctx_no_active["needs"], "build": {"result": "success", "outputs": {}}}}
        self.assertTrue(eval_expr(fallback["if"], ctx_no_active_built))

        # (c) fast-release miss + active_donor=true -> await-donor runs!
        #     (c1) await-donor returns donor_ready=true -> build SKIPPED, fallback-release RUNS!
        ctx_active_hit = {
            **base_ctx,
            "needs": {
                **base_ctx["needs"],
                "fast-release": {"result": "success", "outputs": {"published": "false", "active_donor": "true"}},
                "await-donor": {"result": "success", "outputs": {"donor_ready": "true"}},
            },
        }
        self.assertTrue(eval_expr(await_job["if"], ctx_active_hit))
        self.assertFalse(eval_expr(build["if"], ctx_active_hit))
        self.assertTrue(eval_expr(fallback["if"], ctx_active_hit))

        #     (c2) await-donor returns donor_ready=false -> build RUNS, fallback-release waits for build!
        ctx_active_miss = {
            **ctx_active_hit,
            "needs": {**ctx_active_hit["needs"], "await-donor": {"result": "success", "outputs": {"donor_ready": "false"}}},
        }
        self.assertTrue(eval_expr(build["if"], ctx_active_miss))
        self.assertFalse(eval_expr(fallback["if"], ctx_active_miss))
        ctx_active_miss_built = {**ctx_active_miss, "needs": {**ctx_active_miss["needs"], "build": {"result": "success", "outputs": {}}}}
        self.assertTrue(eval_expr(fallback["if"], ctx_active_miss_built))

        #     (c3) workflow cancelled -> await-donor, build, fallback-release ALL skipped!
        ctx_cancelled = {**ctx_active_hit, "cancelled": True}
        self.assertFalse(eval_expr(await_job["if"], ctx_cancelled))
        self.assertFalse(eval_expr(build["if"], ctx_cancelled))
        self.assertFalse(eval_expr(fallback["if"], ctx_cancelled))

        # install-smoke pins macOS to macos-26.
        smoke_matrix = smoke_doc["jobs"]["install"]["strategy"]["matrix"]["include"]
        mac_entry = next(m for m in smoke_matrix if m["target"] == "aarch64-apple-darwin")
        self.assertEqual(mac_entry["runner"], "macos-26")

    @staticmethod
    def _create_synthetic_fulcio_ca(
        workdir: pathlib.Path,
        *,
        repo: str = "chrono-foundry/hya",
        tag: str = "v0.64.0",
        commit_sha: str | None = "a" * 40,
        owner_id: str | None = "338064108",
        runner_env: str = "github-hosted",
        issuer: str = "https://token.actions.githubusercontent.com",
        suffix: str = "",
    ) -> tuple[pathlib.Path, pathlib.Path, bytes]:
        """Generate a real OpenSSL ECDSA P-256 CA + Fulcio-OID leaf cert for Sigstore tests."""
        label = f"{tag}-{suffix}" if suffix else tag
        ca_key = workdir / f"ca-{label}.key"
        ca_pem = workdir / f"ca-{label}.pem"
        leaf_key = workdir / f"leaf-{label}.key"
        leaf_csr = workdir / f"leaf-{label}.csr"
        leaf_der = workdir / f"leaf-{label}.der"
        ext_cnf = workdir / f"ext-{label}.cnf"
        subprocess.run(
            ["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", str(ca_key)],
            check=True,
            capture_output=True,
        )
        subprocess.run(
            ["openssl", "req", "-x509", "-new", "-key", str(ca_key), "-subj", "/O=test/CN=test-ca", "-days", "2", "-out", str(ca_pem)],
            check=True,
            capture_output=True,
        )
        subprocess.run(
            ["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", str(leaf_key)],
            check=True,
            capture_output=True,
        )
        subprocess.run(
            ["openssl", "req", "-new", "-key", str(leaf_key), "-subj", "/CN=leaf", "-out", str(leaf_csr)],
            check=True,
            capture_output=True,
        )
        ext_lines = [
            "basicConstraints = CA:FALSE",
            "keyUsage = critical, digitalSignature",
            "extendedKeyUsage = codeSigning",
            f"1.3.6.1.4.1.57264.1.8 = ASN1:UTF8String:{issuer}",
            f"1.3.6.1.4.1.57264.1.9 = ASN1:UTF8String:https://github.com/{repo}/.github/workflows/release.yml@refs/tags/{tag}",
            f"1.3.6.1.4.1.57264.1.11 = ASN1:UTF8String:{runner_env}",
            f"1.3.6.1.4.1.57264.1.12 = ASN1:UTF8String:https://github.com/{repo}",
            f"1.3.6.1.4.1.57264.1.14 = ASN1:UTF8String:refs/tags/{tag}",
        ]
        if commit_sha is not None:
            ext_lines.append(f"1.3.6.1.4.1.57264.1.13 = ASN1:UTF8String:{commit_sha}")
        if owner_id is not None:
            ext_lines.append(f"1.3.6.1.4.1.57264.1.17 = ASN1:UTF8String:{owner_id}")
        ext_cnf.write_text("\n".join(ext_lines) + "\n", encoding="utf-8")
        subprocess.run(
            [
                "openssl",
                "x509",
                "-req",
                "-in",
                str(leaf_csr),
                "-CA",
                str(ca_pem),
                "-CAkey",
                str(ca_key),
                "-CAcreateserial",
                "-days",
                "1",
                "-extfile",
                str(ext_cnf),
                "-outform",
                "DER",
                "-out",
                str(leaf_der),
            ],
            check=True,
            capture_output=True,
        )
        return ca_pem, leaf_key, leaf_der.read_bytes()

    @staticmethod
    def _sign_synthetic_bundle(leaf_key: pathlib.Path, leaf_der: bytes, blob_bytes: bytes) -> bytes:
        with tempfile.NamedTemporaryFile(delete=False) as tf:
            tf.write(blob_bytes)
            blob_path = tf.name
        try:
            sig = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(leaf_key), blob_path])
        finally:
            os.unlink(blob_path)
        bundle = {
            "mediaType": "application/vnd.dev.sigstore.bundle.v0.3+json",
            "verificationMaterial": {
                "certificate": {"rawBytes": base64.b64encode(leaf_der).decode("ascii")},
                "tlogEntries": [
                    {
                        "logIndex": "42",
                        "kindVersion": {"kind": "hashedrekord", "version": "0.0.2"},
                        "inclusionProof": {"logIndex": "42", "treeSize": "43"},
                    }
                ],
                "timestampVerificationData": {
                    "rfc3161Timestamps": [{"signedTimestamp": base64.b64encode(b"tsa").decode("ascii")}]
                },
            },
            "messageSignature": {
                "messageDigest": {
                    "algorithm": "SHA2_256",
                    "digest": base64.b64encode(hashlib.sha256(blob_bytes).digest()).decode("ascii"),
                },
                "signature": base64.b64encode(sig).decode("ascii"),
            },
        }
        return (json.dumps(bundle) + "\n").encode("utf-8")

    def test_deterministic_tar_across_order_and_mtimes(self) -> None:
        """Finding 4 PoC: deterministic-tar yields identical digests regardless of creation order/mtimes."""
        script = str(REPO / ".github/scripts/release_ci.py")
        with tempfile.TemporaryDirectory() as tmp:
            t = pathlib.Path(tmp)
            for idx, order in enumerate((("b.txt", "a.txt", "nested/z.bin"), ("nested/z.bin", "a.txt", "b.txt"))):
                root = t / f"run-{idx}"
                pkg = root / "hya-0.64.0-x86_64-unknown-linux-gnu"
                (pkg / "bin").mkdir(parents=True)
                (pkg / "nested").mkdir(parents=True)
                for rel in order:
                    p = pkg / rel
                    p.write_bytes(f"payload-{rel}".encode("utf-8"))
                exe = pkg / "bin/hya"
                exe.write_bytes(b"#!/bin/sh\necho hya\n")
                os.chmod(exe, 0o755)
                os.symlink("hya", pkg / "bin/hya-link")
                # Assign distinct mtimes before normalizing.
                ts = 1700000000 + idx * 86400
                for item in pkg.rglob("*"):
                    if not item.is_symlink():
                        os.utime(item, (ts, ts))
                subprocess.run(
                    ["bash", "-euo", "pipefail", "-c", f'TZ=UTC find "{pkg}" -exec touch -h -t 198001010000.00 {{}} +'],
                    check=True,
                )
                tar_bytes = subprocess.check_output(
                    [sys.executable, script, "deterministic-tar", str(root), "hya-0.64.0-x86_64-unknown-linux-gnu"]
                )
                (t / f"out-{idx}.tar").write_bytes(tar_bytes)

            tar0 = (t / "out-0.tar").read_bytes()
            tar1 = (t / "out-1.tar").read_bytes()
            self.assertEqual(hashlib.sha256(tar0).hexdigest(), hashlib.sha256(tar1).hexdigest())

            # Verify standard `tar -xf` extracts files, executable mode, and symlink cleanly.
            extract_dir = t / "extracted"
            extract_dir.mkdir()
            subprocess.run(["tar", "-xf", str(t / "out-0.tar"), "-C", str(extract_dir)], check=True)
            ext_pkg = extract_dir / "hya-0.64.0-x86_64-unknown-linux-gnu"
            self.assertEqual((ext_pkg / "a.txt").read_bytes(), b"payload-a.txt")
            self.assertEqual((ext_pkg / "nested/z.bin").read_bytes(), b"payload-nested/z.bin")
            self.assertTrue(os.access(ext_pkg / "bin/hya", os.X_OK))
            self.assertTrue((ext_pkg / "bin/hya-link").is_symlink())
            self.assertEqual(os.readlink(ext_pkg / "bin/hya-link"), "hya")

    def test_sigstore_bundle_crypto_verification(self) -> None:
        """Round-3 Findings 2 & 3 PoC: verify real fixture + .1.13 commit SHA + .1.17 owner ID + crypto checks."""
        # 1. Real production Sigstore bundle fixture from crates/hya-backend/tests/fixtures/
        real_bundle = (REPO / "crates/hya-backend/tests/fixtures/release-v0.61.1-abi-sdk.sigstore.json").read_bytes()
        real_digest = "5a5da68b54e93bcbeebc023858a25f41740bc95a03ea387d64a542cfc32fc41c"
        real_sha = "84e802b11e86e394c58d843a478026b7963771e2"
        ok, reason = release_ci.verify_sigstore_bundle(
            real_bundle,
            repo="chrono-foundry/hya",
            tag="v0.61.1",
            expected_sha=real_sha.upper(),  # case-insensitive 40-hex match
            expected_digest_hex=real_digest,
            use_cosign=False,
        )
        self.assertTrue(ok, reason)
        ok, _ = release_ci.verify_sigstore_bundle(
            real_bundle,
            repo="chrono-foundry/hya",
            tag="v0.61.1",
            expected_sha=real_sha,
            expected_digest_hex="0" * 64,
            use_cosign=False,
        )
        self.assertFalse(ok, "tampered digest must be rejected")
        ok, _ = release_ci.verify_sigstore_bundle(
            real_bundle,
            repo="chrono-foundry/hya",
            tag="v0.61.0",
            expected_sha=real_sha,
            expected_digest_hex=real_digest,
            use_cosign=False,
        )
        self.assertFalse(ok, "wrong tag ref/signer must be rejected")
        ok, reason = release_ci.verify_sigstore_bundle(
            real_bundle,
            repo="chrono-foundry/hya",
            tag="v0.61.1",
            expected_sha="b" * 40,
            expected_digest_hex=real_digest,
            use_cosign=False,
        )
        self.assertFalse(ok, "reissued tag with different commit SHA (.1.13) must be rejected")
        self.assertIn(".1.13", reason)
        ok, reason = release_ci.verify_sigstore_bundle(
            real_bundle,
            repo="chrono-foundry/hya",
            tag="v0.61.1",
            expected_sha=real_sha,
            expected_owner_id="999999999",
            expected_digest_hex=real_digest,
            use_cosign=False,
        )
        self.assertFalse(ok, "wrong owner ID (.1.17) must be rejected")
        self.assertIn(".1.17", reason)

        # 2. Synthetic Rekor v2 bundle with OpenSSL ECDSA P-256 + Fulcio OIDs (.1.13 + .1.17)
        with tempfile.TemporaryDirectory() as tmp:
            t = pathlib.Path(tmp)
            sha_a = "a" * 40
            sha_b = "b" * 40
            ca_pem, leaf_key, leaf_der = self._create_synthetic_fulcio_ca(t, tag="v0.64.0", commit_sha=sha_a)
            other_ca_pem, _, _ = self._create_synthetic_fulcio_ca(t, tag="v0.64.1", commit_sha=sha_a)
            blob_a = b"SHA256SUMS payload A\n"
            blob_b = b"SHA256SUMS payload B\n"
            bundle_a = self._sign_synthetic_bundle(leaf_key, leaf_der, blob_a)

            ok, reason = release_ci.verify_sigstore_bundle(
                bundle_a,
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(ca_pem),
                use_cosign=False,
            )
            self.assertTrue(ok, reason)

            # Wrong commit SHA (.1.13) -> REJECTED!
            ok, reason = release_ci.verify_sigstore_bundle(
                bundle_a,
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_b,
                blob_bytes=blob_a,
                ca_bundle_path=str(ca_pem),
                use_cosign=False,
            )
            self.assertFalse(ok, "mismatched .1.13 commit SHA must fail")
            self.assertIn(".1.13", reason)

            # Missing .1.13 -> REJECTED!
            no13_ca, no13_key, no13_der = self._create_synthetic_fulcio_ca(
                t, tag="v0.64.0", commit_sha=None, suffix="no13"
            )
            no13_bundle = self._sign_synthetic_bundle(no13_key, no13_der, blob_a)
            ok, reason = release_ci.verify_sigstore_bundle(
                no13_bundle,
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(no13_ca),
                use_cosign=False,
            )
            self.assertFalse(ok, "missing .1.13 extension must fail")
            self.assertIn(".1.13", reason)

            # Missing .1.17 -> REJECTED!
            no17_ca, no17_key, no17_der = self._create_synthetic_fulcio_ca(
                t, tag="v0.64.0", commit_sha=sha_a, owner_id=None, suffix="no17"
            )
            no17_bundle = self._sign_synthetic_bundle(no17_key, no17_der, blob_a)
            ok, reason = release_ci.verify_sigstore_bundle(
                no17_bundle,
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(no17_ca),
                use_cosign=False,
            )
            self.assertFalse(ok, "missing .1.17 extension must fail")
            self.assertIn(".1.17", reason)

            # Wrong .1.17 -> REJECTED!
            bad17_ca, bad17_key, bad17_der = self._create_synthetic_fulcio_ca(
                t, tag="v0.64.0", commit_sha=sha_a, owner_id="999999999", suffix="bad17"
            )
            bad17_bundle = self._sign_synthetic_bundle(bad17_key, bad17_der, blob_a)
            ok, reason = release_ci.verify_sigstore_bundle(
                bad17_bundle,
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(bad17_ca),
                use_cosign=False,
            )
            self.assertFalse(ok, "wrong .1.17 owner ID must fail")
            self.assertIn(".1.17", reason)

            # Non-official fork repo MUST require expected_owner_id (never omitted!)
            fork_ca, fork_key, fork_der = self._create_synthetic_fulcio_ca(
                t, repo="other-org/hya", tag="v0.64.0", commit_sha=sha_a, owner_id="777777", suffix="fork"
            )
            fork_bundle = self._sign_synthetic_bundle(fork_key, fork_der, blob_a)
            ok, reason = release_ci.verify_sigstore_bundle(
                fork_bundle,
                repo="other-org/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(fork_ca),
                use_cosign=False,
            )
            self.assertFalse(ok, "non-official repo must fail when expected_owner_id is omitted")
            self.assertIn("expected_owner_id", reason)
            ok, reason = release_ci.verify_sigstore_bundle(
                fork_bundle,
                repo="other-org/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                expected_owner_id="777777",
                blob_bytes=blob_a,
                ca_bundle_path=str(fork_ca),
                use_cosign=False,
            )
            self.assertTrue(ok, reason)

            # resolve_expected_owner_id: official repo hardcoded, fork uses env or GET /repos/$REPO.
            with mock.patch.dict(os.environ, {"GITHUB_REPOSITORY_OWNER_ID": "123456"}, clear=False):
                self.assertEqual(
                    release_ci.resolve_expected_owner_id(None, "chrono-foundry/hya"),
                    "338064108",
                )
                self.assertEqual(
                    release_ci.resolve_expected_owner_id(None, "other-org/hya"),
                    "123456",
                )
            with mock.patch.dict(os.environ, {"GITHUB_REPOSITORY_OWNER_ID": ""}, clear=False):
                fake_client = mock.MagicMock()
                fake_client.api_base = "https://api.github.com/repos/other-org/hya"
                fake_client.get.return_value = {"owner": {"id": 777777}}
                self.assertEqual(
                    release_ci.resolve_expected_owner_id(fake_client, "other-org/hya"),
                    "777777",
                )
                fake_client.get.assert_called_once_with("", full_url="https://api.github.com/repos/other-org/hya")
                with self.assertRaises(RuntimeError):
                    release_ci.resolve_expected_owner_id(None, "other-org/hya")

            # Stale sig A paired with new blob B -> REJECTED!
            ok, _ = release_ci.verify_sigstore_bundle(
                bundle_a,
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_b,
                ca_bundle_path=str(ca_pem),
                use_cosign=False,
            )
            self.assertFalse(ok, "stale sig A + blob B must fail verification")

            # Forged messageDigest matching blob B but ECDSA signature still over blob A -> REJECTED!
            forged = json.loads(bundle_a.decode("utf-8"))
            forged["messageSignature"]["messageDigest"]["digest"] = base64.b64encode(
                hashlib.sha256(blob_b).digest()
            ).decode("ascii")
            ok, reason = release_ci.verify_sigstore_bundle(
                json.dumps(forged).encode("utf-8"),
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_b,
                ca_bundle_path=str(ca_pem),
                use_cosign=False,
            )
            self.assertFalse(ok, "forged digest with mismatched ECDSA signature must fail")
            self.assertIn("cryptographic verification failed", reason)

            # Leaf cert not chained to trusted CA -> REJECTED!
            ok, reason = release_ci.verify_sigstore_bundle(
                bundle_a,
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(other_ca_pem),
                use_cosign=False,
            )
            self.assertFalse(ok, "untrusted CA chain must be rejected")
            self.assertIn("chain", reason)

            # DSSE envelope -> REJECTED!
            dsse = json.loads(bundle_a.decode("utf-8"))
            dsse["dsseEnvelope"] = {"payload": ""}
            ok, reason = release_ci.verify_sigstore_bundle(
                json.dumps(dsse).encode("utf-8"),
                repo="chrono-foundry/hya",
                tag="v0.64.0",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(ca_pem),
                use_cosign=False,
            )
            self.assertFalse(ok)
            self.assertIn("DSSE", reason)

            # Non-github-hosted runner -> REJECTED!
            sh_ca, sh_key, sh_der = self._create_synthetic_fulcio_ca(
                t, tag="v0.64.2", commit_sha=sha_a, runner_env="self-hosted"
            )
            sh_bundle = self._sign_synthetic_bundle(sh_key, sh_der, blob_a)
            ok, reason = release_ci.verify_sigstore_bundle(
                sh_bundle,
                repo="chrono-foundry/hya",
                tag="v0.64.2",
                expected_sha=sha_a,
                blob_bytes=blob_a,
                ca_bundle_path=str(sh_ca),
                use_cosign=False,
            )
            self.assertFalse(ok)
            self.assertIn("runner environment", reason)

            # Cosign verify-blob integration: exact identity/issuer flags & fail-closed on non-zero exit.
            fake_bin = t / "fake_bin"
            fake_bin.mkdir()
            cosign_log = t / "cosign_args.txt"
            fake_cosign = fake_bin / "cosign"
            fake_cosign.write_text(
                f"#!/bin/sh\nprintf '%s\\n' \"$@\" > {cosign_log}\nexit \"${{FAKE_COSIGN_RC:-0}}\"\n",
                encoding="utf-8",
            )
            os.chmod(fake_cosign, 0o755)
            patched_env = {**os.environ, "PATH": f"{fake_bin}:{os.environ.get('PATH', '')}"}
            with mock.patch.dict(os.environ, {**patched_env, "FAKE_COSIGN_RC": "0"}, clear=True):
                ok, reason = release_ci.verify_sigstore_bundle(
                    bundle_a,
                    repo="chrono-foundry/hya",
                    tag="v0.64.0",
                    expected_sha=sha_a,
                    blob_bytes=blob_a,
                    ca_bundle_path=str(ca_pem),
                    use_cosign=True,
                )
            self.assertTrue(ok, reason)
            logged = cosign_log.read_text(encoding="utf-8").splitlines()
            self.assertEqual(logged[0], "verify-blob")
            self.assertIn("--certificate-identity", logged)
            self.assertIn("https://github.com/chrono-foundry/hya/.github/workflows/release.yml@refs/tags/v0.64.0", logged)
            self.assertIn("--certificate-oidc-issuer", logged)
            self.assertIn("https://token.actions.githubusercontent.com", logged)

            with mock.patch.dict(os.environ, {**patched_env, "FAKE_COSIGN_RC": "1"}, clear=True):
                ok, reason = release_ci.verify_sigstore_bundle(
                    bundle_a,
                    repo="chrono-foundry/hya",
                    tag="v0.64.0",
                    expected_sha=sha_a,
                    blob_bytes=blob_a,
                    ca_bundle_path=str(ca_pem),
                    use_cosign=True,
                )
            self.assertFalse(ok)
            self.assertIn("cosign verify-blob failed", reason)

    def test_release_yml_inline_gate_runs_before_release_ci_fetch(self) -> None:
        """Round-3 Finding 5 PoC: inline Step 1 gate in release.yml enforces tag/main/ci-gate without release_ci.py."""
        if yaml is None:
            self.skipTest("PyYAML not installed")
        doc = yaml.safe_load(repo_text(".github/workflows/release.yml"))
        fast_step0 = doc["jobs"]["fast-release"]["steps"][0]["run"]
        fb_step0 = doc["jobs"]["fallback-release"]["steps"][0]["run"]
        self.assertEqual(fast_step0, fb_step0)
        self.assertLess(len(fast_step0), 6500)
        self.assertNotIn("release_ci.py", fast_step0)
        m = re.search(r"python3 - <<'PY'\n(.*?)\nPY\b", fast_step0, re.S)
        self.assertIsNotNone(m)
        inline_py = m.group(1)

        routes: dict[str, tuple[int, bytes]] = {}
        repo = "chrono-foundry/hya"
        sha = "a" * 40

        def set_json(path: str, payload: object, status: int = 200) -> None:
            routes[path] = (status, json.dumps(payload).encode("utf-8"))

        class GateHandler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                status, data = routes.get(self.path, (404, b'{"message":"Not Found"}'))
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, format: str, *args: object) -> None:
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), GateHandler)
        base = f"http://127.0.0.1:{server.server_address[1]}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            def seed_ok() -> None:
                routes.clear()
                set_json(f"/repos/{repo}/compare/{sha}...main?per_page=1", {"status": "identical"})
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 700,
                                "run_number": 50,
                                "created_at": "2026-06-01T00:00:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                    {"workflow_runs": []},
                )
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                    {
                        "check_runs": [
                            {
                                "name": "ci-gate",
                                "app": {"slug": "github-actions"},
                                "status": "completed",
                                "conclusion": "success",
                                "details_url": f"https://github.com/{repo}/actions/runs/700/job/11",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/700/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "darwin-lint", "conclusion": "success"},
                            {"name": "build-bin", "conclusion": "success"},
                            {"name": "frontend", "conclusion": "success"},
                            {"name": "tui", "conclusion": "skipped"},
                            {"name": "docs", "conclusion": "success"},
                            {"name": "ci-gate", "conclusion": "success"},
                        ]
                    },
                )

            def run_inline(tag: str = "v0.64.0") -> subprocess.CompletedProcess[str]:
                env = {
                    **os.environ,
                    "GITHUB_API_URL": base,
                    "GITHUB_SERVER_URL": "https://github.com",
                    "GITHUB_REPOSITORY": repo,
                    "GITHUB_SHA": sha,
                    "GITHUB_REF_NAME": tag,
                    "GH_TOKEN": "tok",
                }
                return subprocess.run([sys.executable, "-c", inline_py], env=env, capture_output=True, text=True, check=False)

            seed_ok()
            res = run_inline("v0.64.0")
            self.assertEqual(res.returncode, 0, res.stderr)

            # Invalid tag regex -> rejected before any API call or release_ci.py fetch.
            res = run_inline("v0.64")
            self.assertNotEqual(res.returncode, 0)

            # Non-main commit (diverged) -> rejected.
            seed_ok()
            set_json(f"/repos/{repo}/compare/{sha}...main?per_page=1", {"status": "diverged"})
            self.assertNotEqual(run_inline().returncode, 0)

            # Spoofed evil-app ci-gate -> rejected.
            seed_ok()
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "evil-app"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/700/job/11",
                        }
                    ]
                },
            )
            self.assertNotEqual(run_inline().returncode, 0)

            # Round-5 Finding 6 PoC (a): Failed push (`build-bin` failed) + green workflow_dispatch(scope=docs) -> REJECTED!
            seed_ok()
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 700,
                            "run_number": 50,
                            "created_at": "2026-06-01T00:00:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "push",
                            "status": "completed",
                            "conclusion": "failure",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 701,
                            "run_number": 51,
                            "created_at": "2026-06-01T00:05:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "github-actions"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/701/job/12",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/700/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success"},
                        {"name": "darwin-lint", "conclusion": "success"},
                        {"name": "build-bin", "conclusion": "failure"},
                        {"name": "frontend", "conclusion": "success"},
                        {"name": "tui", "conclusion": "skipped"},
                        {"name": "docs", "conclusion": "success"},
                        {"name": "ci-gate", "conclusion": "failure"},
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/701/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success"},
                        {"name": "darwin-lint", "conclusion": "skipped"},
                        {"name": "build-bin", "conclusion": "skipped"},
                        {"name": "frontend", "conclusion": "skipped"},
                        {"name": "tui", "conclusion": "skipped"},
                        {"name": "docs", "conclusion": "success"},
                        {"name": "ci-gate", "conclusion": "success"},
                    ]
                },
            )
            res = run_inline()
            self.assertNotEqual(res.returncode, 0, "docs-only dispatch must NEVER supersede failed push build-bin")
            self.assertIn("build-bin", res.stderr)

            # Round-5 Finding 6 PoC (b): Passing push + failed docs dispatch #1 + passing docs dispatch #2 -> ADMITTED!
            seed_ok()
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 701,
                            "run_number": 51,
                            "created_at": "2026-06-01T00:05:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "failure",
                        },
                        {
                            "id": 702,
                            "run_number": 52,
                            "created_at": "2026-06-01T00:10:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "success",
                        },
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "github-actions"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/702/job/13",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/701/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success"},
                        {"name": "darwin-lint", "conclusion": "skipped"},
                        {"name": "build-bin", "conclusion": "skipped"},
                        {"name": "frontend", "conclusion": "skipped"},
                        {"name": "tui", "conclusion": "skipped"},
                        {"name": "docs", "conclusion": "failure"},
                        {"name": "ci-gate", "conclusion": "failure"},
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/702/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success"},
                        {"name": "darwin-lint", "conclusion": "skipped"},
                        {"name": "build-bin", "conclusion": "skipped"},
                        {"name": "frontend", "conclusion": "skipped"},
                        {"name": "tui", "conclusion": "skipped"},
                        {"name": "docs", "conclusion": "success"},
                        {"name": "ci-gate", "conclusion": "success"},
                    ]
                },
            )
            res = run_inline()
            self.assertEqual(
                res.returncode,
                0,
                f"resolved docs dispatch after green main push must be admitted: {res.stderr}",
            )

            # Partial workflow_dispatch(scope=docs) with NO push baseline -> REJECTED!
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {"workflow_runs": []},
            )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 702,
                            "run_number": 52,
                            "created_at": "2026-06-01T00:10:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            )
            res = run_inline()
            self.assertNotEqual(res.returncode, 0, "partial workflow_dispatch without baseline must be rejected")
            self.assertIn("baseline", res.stderr)

            # Failed push (`build-bin` failed) + FULL workflow_dispatch(scope=all) -> ADMITTED!
            seed_ok()
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 700,
                            "run_number": 50,
                            "created_at": "2026-06-01T00:00:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "push",
                            "status": "completed",
                            "conclusion": "failure",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 701,
                            "run_number": 51,
                            "created_at": "2026-06-01T00:05:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "github-actions"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/701/job/12",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/700/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success"},
                        {"name": "build-bin", "conclusion": "failure"},
                        {"name": "ci-gate", "conclusion": "failure"},
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/701/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success"},
                        {"name": "darwin-lint", "conclusion": "success"},
                        {"name": "build-bin", "conclusion": "success"},
                        {"name": "frontend", "conclusion": "success"},
                        {"name": "tui", "conclusion": "skipped"},
                        {"name": "docs", "conclusion": "success"},
                        {"name": "ci-gate", "conclusion": "success"},
                    ]
                },
            )
            res = run_inline()
            self.assertEqual(res.returncode, 0, f"full workflow_dispatch recovering failed push must pass: {res.stderr}")

            # Round-5 Finding 7 PoC: >100 PR runs cannot hide green push run, AND page-2 push/check-runs pagination works!
            seed_ok()
            # Unfiltered endpoint intentionally NOT registered (would 404 if called!); server-filtered event=push paginates page 1 + page 2.
            page1_push = [
                {
                    "id": 9000 + i,
                    "run_number": 100 + i,
                    "created_at": f"2026-06-01T00:{i // 60:02d}:{i % 60:02d}Z",
                    "head_sha": sha,
                    "head_repository": {"full_name": repo},
                    "event": "push",
                    "status": "completed",
                    "conclusion": "success",
                }
                for i in range(100)
            ]
            for r in page1_push:
                set_json(
                    f"/repos/{repo}/actions/runs/{r['id']}/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "docs", "conclusion": "success"},
                            {"name": "ci-gate", "conclusion": "success"},
                        ]
                    },
                )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {"workflow_runs": page1_push},
            )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=2",
                {
                    "workflow_runs": [
                        {
                            "id": 9500,
                            "run_number": 250,
                            "created_at": "2026-06-01T02:00:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "push",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/9500/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success"},
                        {"name": "darwin-lint", "conclusion": "success"},
                        {"name": "build-bin", "conclusion": "success"},
                        {"name": "frontend", "conclusion": "success"},
                        {"name": "tui", "conclusion": "skipped"},
                        {"name": "docs", "conclusion": "success"},
                        {"name": "ci-gate", "conclusion": "success"},
                    ]
                },
            )
            # Put 100 unrelated PR check-runs on page 1 and the real ci-gate for run 9500 on page 2!
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "github-actions"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/{1000 + i}/job/1",
                        }
                        for i in range(100)
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=2",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "github-actions"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/9500/job/99",
                        }
                    ]
                },
            )
            res = run_inline()
            self.assertEqual(res.returncode, 0, f"page-2 push run and page-2 ci-gate check-run must be found: {res.stderr}")

            # Round-6 Finding 1 PoC (a): Failed Rust `build-bin` + green frontend-only `workflow_dispatch`
            # (`darwin-lint: skipped`, `build-bin: success` with Rust tests skipped) MUST be REJECTED!
            seed_ok()
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 710,
                            "run_number": 60,
                            "run_attempt": 1,
                            "created_at": "2026-06-01T00:00:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "push",
                            "status": "completed",
                            "conclusion": "failure",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 711,
                            "run_number": 61,
                            "run_attempt": 1,
                            "created_at": "2026-06-01T00:05:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "github-actions"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/711/job/1",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/710/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-06-01T00:01:00Z"},
                        {"name": "darwin-lint", "conclusion": "success", "completed_at": "2026-06-01T00:02:00Z"},
                        {"name": "build-bin", "conclusion": "failure", "completed_at": "2026-06-01T00:03:00Z"},
                        {"name": "frontend", "conclusion": "success", "completed_at": "2026-06-01T00:02:00Z"},
                        {"name": "docs", "conclusion": "success", "completed_at": "2026-06-01T00:02:00Z"},
                        {"name": "ci-gate", "conclusion": "failure", "completed_at": "2026-06-01T00:03:05Z"},
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/711/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-06-01T00:06:00Z"},
                        {"name": "darwin-lint", "conclusion": "skipped", "completed_at": "2026-06-01T00:06:01Z"},
                        {
                            "name": "build-bin",
                            "conclusion": "success",
                            "completed_at": "2026-06-01T00:06:10Z",
                            "steps": [
                                {"name": "Lookup cached prebuilt binaries", "conclusion": "success"},
                                {"name": "workspace unit and integration tests", "conclusion": "skipped"},
                            ],
                        },
                        {"name": "frontend", "conclusion": "success", "completed_at": "2026-06-01T00:06:30Z"},
                        {"name": "tui", "conclusion": "success", "completed_at": "2026-06-01T00:07:00Z"},
                        {"name": "docs", "conclusion": "skipped", "completed_at": "2026-06-01T00:06:01Z"},
                        {"name": "ci-gate", "conclusion": "success", "completed_at": "2026-06-01T00:07:05Z"},
                    ]
                },
            )
            res = run_inline()
            self.assertNotEqual(res.returncode, 0, "frontend-only build-bin must NEVER supersede failed Rust build-bin")
            self.assertIn("build-bin(rust)", res.stderr)
            # Verify release_ci.validate_tag_on_main_and_ci_gate enforces the exact same rule!
            gate_client = release_ci.GitHubClient(api_url=base, repo=repo, token="tok")
            with self.assertRaises(SystemExit) as ctx_f1a:
                release_ci.validate_tag_on_main_and_ci_gate(gate_client, tag="v0.64.0", sha=sha)
            self.assertIn("build-bin(rust)", str(ctx_f1a.exception))

            # Round-6 Finding 1 PoC (b): Standalone `tui` failure is NOT superseded by `build-bin(rust)`
            # when co-located PTY steps were skipped (e.g. scope=rust, tui=false), and IS superseded ONLY
            # when co-located PTY steps actually ran and succeeded!
            set_json(
                f"/repos/{repo}/actions/runs/710/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-06-01T00:01:00Z"},
                        {"name": "darwin-lint", "conclusion": "skipped", "completed_at": "2026-06-01T00:01:01Z"},
                        {"name": "build-bin", "conclusion": "success", "completed_at": "2026-06-01T00:01:10Z"},
                        {"name": "frontend", "conclusion": "success", "completed_at": "2026-06-01T00:01:20Z"},
                        {"name": "tui", "conclusion": "failure", "completed_at": "2026-06-01T00:02:00Z"},
                        {"name": "docs", "conclusion": "skipped", "completed_at": "2026-06-01T00:01:01Z"},
                        {"name": "ci-gate", "conclusion": "failure", "completed_at": "2026-06-01T00:02:05Z"},
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/711/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-06-01T00:06:00Z"},
                        {"name": "darwin-lint", "conclusion": "success", "completed_at": "2026-06-01T00:06:30Z"},
                        {
                            "name": "build-bin",
                            "conclusion": "success",
                            "completed_at": "2026-06-01T00:07:00Z",
                            "steps": [
                                {"name": "workspace unit and integration tests", "conclusion": "success"},
                                {"name": "install TUI packages for co-located PTY suite", "conclusion": "skipped"},
                                {"name": "TUI real-PTY parity suite", "conclusion": "skipped"},
                            ],
                        },
                        {"name": "frontend", "conclusion": "skipped", "completed_at": "2026-06-01T00:06:01Z"},
                        {"name": "tui", "conclusion": "skipped", "completed_at": "2026-06-01T00:06:01Z"},
                        {"name": "docs", "conclusion": "skipped", "completed_at": "2026-06-01T00:06:01Z"},
                        {"name": "ci-gate", "conclusion": "success", "completed_at": "2026-06-01T00:07:05Z"},
                    ]
                },
            )
            res = run_inline()
            self.assertNotEqual(res.returncode, 0, "Rust build-bin with skipped co-located PTY must NOT supersede failed tui")
            self.assertIn("tui", res.stderr)
            with self.assertRaises(SystemExit) as ctx_f1b:
                release_ci.validate_tag_on_main_and_ci_gate(gate_client, tag="v0.64.0", sha=sha)
            self.assertIn("tui", str(ctx_f1b.exception))

            # Now mark co-located PTY steps as succeeded on run 711 -> MUST admit!
            set_json(
                f"/repos/{repo}/actions/runs/711/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-06-01T00:06:00Z"},
                        {"name": "darwin-lint", "conclusion": "success", "completed_at": "2026-06-01T00:06:30Z"},
                        {
                            "name": "build-bin",
                            "conclusion": "success",
                            "completed_at": "2026-06-01T00:07:00Z",
                            "steps": [
                                {"name": "workspace unit and integration tests", "conclusion": "success"},
                                {"name": "install TUI packages for co-located PTY suite", "conclusion": "success"},
                                {"name": "TUI real-PTY parity suite", "conclusion": "success"},
                            ],
                        },
                        {"name": "frontend", "conclusion": "success", "completed_at": "2026-06-01T00:06:40Z"},
                        {"name": "tui", "conclusion": "skipped", "completed_at": "2026-06-01T00:06:01Z"},
                        {"name": "docs", "conclusion": "success", "completed_at": "2026-06-01T00:06:45Z"},
                        {"name": "ci-gate", "conclusion": "success", "completed_at": "2026-06-01T00:07:05Z"},
                    ]
                },
            )
            res = run_inline()
            self.assertEqual(res.returncode, 0, f"build-bin(rust) with passing co-located PTY must supersede failed tui: {res.stderr}")
            self.assertEqual(release_ci.validate_tag_on_main_and_ci_gate(gate_client, tag="v0.64.0", sha=sha), 711)

            # Round-6 Finding 1 PoC (c): `build-bin: success` with `workspace unit and integration tests: skipped`
            # must NEVER be credited as `build-bin(rust)` even if darwin-lint succeeded!
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {"workflow_runs": []},
            )
            set_json(
                f"/repos/{repo}/actions/runs/711/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-06-01T00:06:00Z"},
                        {"name": "darwin-lint", "conclusion": "success", "completed_at": "2026-06-01T00:06:30Z"},
                        {
                            "name": "build-bin",
                            "conclusion": "success",
                            "completed_at": "2026-06-01T00:07:00Z",
                            "steps": [
                                {"name": "workspace unit and integration tests", "conclusion": "skipped"},
                            ],
                        },
                        {"name": "frontend", "conclusion": "success", "completed_at": "2026-06-01T00:06:40Z"},
                        {"name": "docs", "conclusion": "success", "completed_at": "2026-06-01T00:06:45Z"},
                        {"name": "ci-gate", "conclusion": "success", "completed_at": "2026-06-01T00:07:05Z"},
                    ]
                },
            )
            res = run_inline()
            self.assertNotEqual(res.returncode, 0, "skipped workspace tests must not satisfy build-bin(rust) baseline")
            self.assertIn("baseline", res.stderr)

            # Round-6 Finding 3 PoC: Re-run `push` attempt 2 (older created_at=13:53Z, newer job completed_at=14:04:48.9Z)
            # MUST sort AFTER an intermediate failed `workflow_dispatch` (created_at=13:56Z, completed_at=13:58:00.123Z)
            # — AND vice versa when a rerun with older created_at FAILS after a passing intermediate dispatch!
            seed_ok()
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 48561280108,
                            "run_number": 50,
                            "run_attempt": 2,
                            "created_at": "2026-12-10T13:53:12Z",
                            "updated_at": "2026-12-10T14:04:49Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "push",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 48561299999,
                            "run_number": 51,
                            "run_attempt": 1,
                            "created_at": "2026-12-10T13:56:00Z",
                            "updated_at": "2026-12-10T13:58:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "failure",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                {
                    "check_runs": [
                        {
                            "name": "ci-gate",
                            "app": {"slug": "github-actions"},
                            "status": "completed",
                            "conclusion": "success",
                            "details_url": f"https://github.com/{repo}/actions/runs/48561280108/job/149211823898",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/48561280108/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-12-10T13:53:22Z"},
                        {"name": "darwin-lint", "conclusion": "success", "completed_at": "2026-12-10T13:54:54Z"},
                        {
                            "name": "build-bin",
                            "conclusion": "success",
                            "completed_at": "2026-12-10T14:04:43.9Z",
                            "steps": [
                                {"name": "workspace unit and integration tests", "conclusion": "success"},
                                {"name": "install TUI packages for co-located PTY suite", "conclusion": "success"},
                                {"name": "TUI real-PTY parity suite", "conclusion": "success"},
                            ],
                        },
                        {"name": "frontend", "conclusion": "success", "completed_at": "2026-12-10T13:53:48Z"},
                        {"name": "docs", "conclusion": "success", "completed_at": "2026-12-10T13:53:43Z"},
                        {"name": "tui", "conclusion": "skipped", "completed_at": "2026-12-10T14:04:43Z"},
                        {"name": "ci-gate", "conclusion": "success", "completed_at": "2026-12-10T14:04:48.9Z"},
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/48561299999/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-12-10T13:56:10Z"},
                        {"name": "darwin-lint", "conclusion": "success", "completed_at": "2026-12-10T13:57:00Z"},
                        {"name": "build-bin", "conclusion": "failure", "completed_at": "2026-12-10T13:58:00.123Z"},
                        {"name": "ci-gate", "conclusion": "failure", "completed_at": "2026-12-10T13:58:01.123Z"},
                    ]
                },
            )
            res = run_inline()
            self.assertEqual(res.returncode, 0, f"green rerun attempt 2 completing later must sort last and admit: {res.stderr}")
            self.assertEqual(release_ci.validate_tag_on_main_and_ci_gate(gate_client, tag="v0.64.0", sha=sha), 48561280108)

            # Reverse: fractional-second numeric ordering (14:04:48.9Z > 14:04:48.123Z) where the later rerun FAILED!
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 48561280108,
                            "run_number": 50,
                            "run_attempt": 2,
                            "created_at": "2026-12-10T13:53:12Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "push",
                            "status": "completed",
                            "conclusion": "failure",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                {
                    "workflow_runs": [
                        {
                            "id": 48561299999,
                            "run_number": 51,
                            "run_attempt": 1,
                            "created_at": "2026-12-10T13:56:00Z",
                            "head_sha": sha,
                            "head_repository": {"full_name": repo},
                            "event": "workflow_dispatch",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/48561280108/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-12-10T13:53:22Z"},
                        {"name": "build-bin", "conclusion": "failure", "completed_at": "2026-12-10T14:04:48.9Z"},
                        {"name": "ci-gate", "conclusion": "failure", "completed_at": "2026-12-10T14:04:48.9Z"},
                    ]
                },
            )
            set_json(
                f"/repos/{repo}/actions/runs/48561299999/jobs?per_page=100&page=1",
                {
                    "jobs": [
                        {"name": "changes", "conclusion": "success", "completed_at": "2026-12-10T14:04:48.100Z"},
                        {"name": "darwin-lint", "conclusion": "success", "completed_at": "2026-12-10T14:04:48.110Z"},
                        {"name": "build-bin", "conclusion": "success", "completed_at": "2026-12-10T14:04:48.120Z"},
                        {"name": "frontend", "conclusion": "success", "completed_at": "2026-12-10T14:04:48.121Z"},
                        {"name": "docs", "conclusion": "success", "completed_at": "2026-12-10T14:04:48.122Z"},
                        {"name": "ci-gate", "conclusion": "success", "completed_at": "2026-12-10T14:04:48.123Z"},
                    ]
                },
            )
            res = run_inline()
            self.assertNotEqual(res.returncode, 0, "failed rerun at .9Z must sort AFTER passing dispatch at .123Z and reject")
            self.assertIn("48561280108", res.stderr)
            with self.assertRaises(SystemExit) as ctx_f3:
                release_ci.validate_tag_on_main_and_ci_gate(gate_client, tag="v0.64.0", sha=sha)
            self.assertIn("48561280108", str(ctx_f3.exception))
        finally:
            server.shutdown()
            server.server_close()

    @staticmethod
    def _synthetic_lifecycle_ledger() -> dict[str, Any]:
        return {
            "reserved_fields": {},
            "interfaces": [
                {
                    "name": "hya.native.v3.host.SessionStore",
                    "id": 1,
                    "revision": 1,
                    "introduced_in": "0.55.0",
                    "methods": [
                        {"name": "SessionExists", "id": 1, "revision": 1, "introduced_in": "0.55.0"},
                        {"name": "ReadEvents", "id": 2, "revision": 1, "introduced_in": "0.55.0"},
                    ],
                },
                {
                    "name": "hya.native.v3.host.CatalogReader",
                    "id": 6,
                    "revision": 2,
                    "introduced_in": "0.55.0",
                    "methods": [
                        {"name": "GetAgent", "id": 1, "revision": 1, "introduced_in": "0.55.0"},
                        {"name": "GetRuntimeContext", "id": 9, "revision": 2, "introduced_in": "0.63.0"},
                    ],
                },
            ],
        }

    @staticmethod
    def _build_abi_manifest_bytes(
        target: str,
        *,
        version: str = "0.64.0",
        abi_version: str = "3.0.0",
        ledger: dict[str, Any] | None = None,
    ) -> bytes:
        manifest = release_ci.reconstruct_expected_abi_manifest(
            ledger if ledger is not None else WorkflowTests._synthetic_lifecycle_ledger(),
            target=target,
            version=version,
            abi_version=abi_version,
        )
        return (json.dumps(manifest, indent=2) + "\n").encode("utf-8")

    @staticmethod
    def _build_sdk_tar_gz(
        target: str,
        *,
        sdk_version: str = "0.1.0",
        salt: str = "",
        ledger: dict[str, Any] | None = None,
        include_lifecycle: bool = True,
    ) -> bytes:
        sdk_manifest = {
            "abi_major": 3,
            "sdk_version": sdk_version,
            "target": target,
        }
        manifest_raw = (json.dumps(sdk_manifest, indent=2) + "\n").encode("utf-8")
        lc_obj = ledger if ledger is not None else WorkflowTests._synthetic_lifecycle_ledger()
        lc_raw = (json.dumps(lc_obj, indent=2) + "\n").encode("utf-8")
        buf = io.BytesIO()
        with tarfile.open(fileobj=buf, mode="w:gz") as tf:
            ti = tarfile.TarInfo("abi-manifest.json")
            ti.size = len(manifest_raw)
            ti.mtime = 315532800
            tf.addfile(ti, io.BytesIO(manifest_raw))
            if include_lifecycle:
                ti_lc = tarfile.TarInfo("crates/hya-native-v3-wire/src/lifecycle.json")
                ti_lc.size = len(lc_raw)
                ti_lc.mtime = 315532800
                tf.addfile(ti_lc, io.BytesIO(lc_raw))
            if salt:
                salt_raw = f"sdk:{sdk_version}:{target}:{salt}".encode("utf-8")
                ti2 = tarfile.TarInfo("SALT")
                ti2.size = len(salt_raw)
                ti2.mtime = 315532800
                tf.addfile(ti2, io.BytesIO(salt_raw))
        return buf.getvalue()

    def test_verify_target_abi_manifests_full_lifecycle_reconstruction(self) -> None:
        """Round-5 Finding 5 PoC: full standalone abi-manifest reconstruction from signed SDK lifecycle.json."""
        target = "aarch64-apple-darwin"
        # Use a ledger exercising active, deprecated, removable, and retired interface/method states.
        ledger = {
            "reserved_fields": {},
            "interfaces": [
                {
                    "name": "hya.native.v3.host.SessionStore",
                    "id": 1,
                    "revision": 1,
                    "introduced_in": "0.55.0",
                    "methods": [
                        {"name": "SessionExists", "id": 1, "revision": 1, "introduced_in": "0.55.0"},
                        {
                            "name": "LegacyRead",
                            "id": 2,
                            "revision": 1,
                            "introduced_in": "0.55.0",
                            "deprecated_in": "0.60.0",
                            "remove_after": "0.64.0",
                        },
                        {
                            "name": "VeryOldRead",
                            "id": 3,
                            "revision": 1,
                            "introduced_in": "0.55.0",
                            "deprecated_in": "0.58.0",
                            "remove_after": "0.62.0",
                        },
                    ],
                },
                {
                    "name": "hya.native.v3.host.RetiredIface",
                    "id": 99,
                    "revision": 1,
                    "introduced_in": "0.55.0",
                    "deprecated_in": "0.58.0",
                    "remove_after": "0.60.0",
                    "retired": True,
                    "methods": [
                        {"name": "OldMethod", "id": 1, "revision": 1, "introduced_in": "0.55.0"},
                    ],
                },
            ],
        }
        sdk_bytes = self._build_sdk_tar_gz(target, sdk_version="0.1.0", ledger=ledger)
        manifest_bytes = self._build_abi_manifest_bytes(target, version="0.64.0", abi_version="3.0.0", ledger=ledger)
        parsed = json.loads(manifest_bytes.decode("utf-8"))
        # Retired interface excluded from live interfaces/revisions maps, retained as retired in interface_table.
        self.assertNotIn("hya.native.v3.host.RetiredIface", parsed["interfaces"])
        self.assertNotIn("hya.native.v3.host.RetiredIface", parsed["revisions"])
        statuses = {m["name"]: m["status"] for m in parsed["interface_table"][0]["methods"]}
        self.assertEqual(statuses, {"SessionExists": "active", "LegacyRead": "deprecated", "VeryOldRead": "removable"})
        self.assertEqual(parsed["interface_table"][1]["status"], "retired")
        self.assertEqual(parsed["interface_table"][1]["methods"][0]["status"], "retired")

        ok, reason = release_ci.verify_target_abi_manifests(
            target=target,
            standalone_bytes=manifest_bytes,
            sdk_tar_gz_bytes=sdk_bytes,
            version="0.64.0",
            abi_version="3.0.0",
            sdk_version="0.1.0",
        )
        self.assertTrue(ok, reason)

        # Missing interface_table -> REJECTED!
        no_table = dict(parsed)
        del no_table["interface_table"]
        ok, reason = release_ci.verify_target_abi_manifests(
            target=target,
            standalone_bytes=json.dumps(no_table).encode("utf-8"),
            sdk_tar_gz_bytes=sdk_bytes,
            version="0.64.0",
            abi_version="3.0.0",
            sdk_version="0.1.0",
        )
        self.assertFalse(ok)
        self.assertIn("interface_table", reason)

        # Altered method status in interface_table -> REJECTED!
        corrupt_table = json.loads(manifest_bytes.decode("utf-8"))
        corrupt_table["interface_table"][0]["methods"][1]["status"] = "active"
        ok, reason = release_ci.verify_target_abi_manifests(
            target=target,
            standalone_bytes=json.dumps(corrupt_table).encode("utf-8"),
            sdk_tar_gz_bytes=sdk_bytes,
            version="0.64.0",
            abi_version="3.0.0",
            sdk_version="0.1.0",
        )
        self.assertFalse(ok)
        self.assertIn("interface_table", reason)

        # Bool masquerading as int (True == 1 in Python) -> REJECTED!
        bool_tamper = json.loads(manifest_bytes.decode("utf-8"))
        bool_tamper["interfaces"]["hya.native.v3.host.SessionStore"] = True
        ok, reason = release_ci.verify_target_abi_manifests(
            target=target,
            standalone_bytes=json.dumps(bool_tamper).encode("utf-8"),
            sdk_tar_gz_bytes=sdk_bytes,
            version="0.64.0",
            abi_version="3.0.0",
            sdk_version="0.1.0",
        )
        self.assertFalse(ok)
        self.assertIn("interfaces", reason)

        # Missing lifecycle.json in SDK tarball -> REJECTED!
        no_lc_sdk = self._build_sdk_tar_gz(target, sdk_version="0.1.0", include_lifecycle=False)
        ok, reason = release_ci.verify_target_abi_manifests(
            target=target,
            standalone_bytes=manifest_bytes,
            sdk_tar_gz_bytes=no_lc_sdk,
            version="0.64.0",
            abi_version="3.0.0",
            sdk_version="0.1.0",
        )
        self.assertFalse(ok)
        self.assertIn("lifecycle.json", reason)

        # Real repo crates/hya-native-v3-wire/src/lifecycle.json reconstructs cleanly!
        real_ledger = json.loads((REPO / "crates/hya-native-v3-wire/src/lifecycle.json").read_text(encoding="utf-8"))
        real_sdk = self._build_sdk_tar_gz(target, sdk_version="0.1.0", ledger=real_ledger)
        real_manifest = self._build_abi_manifest_bytes(target, version="0.63.0", abi_version="3.0.0", ledger=real_ledger)
        ok, reason = release_ci.verify_target_abi_manifests(
            target=target,
            standalone_bytes=real_manifest,
            sdk_tar_gz_bytes=real_sdk,
            version="0.63.0",
            abi_version="3.0.0",
            sdk_version="0.1.0",
        )
        self.assertTrue(ok, reason)

    @staticmethod
    def _build_target_zip(
        target: str,
        *,
        version: str = "0.64.0",
        abi_version: str = "3.0.0",
        sdk_version: str = "0.1.0",
        tree_sha: str = "b" * 40,
        wf_sha256: str = "",
        script_sha256: str = "",
        event_name: str = "push",
        pr_base_sha: str = "",
        include_provenance: bool = True,
        corrupt_archive_bytes: bool = False,
        extra_sha_line: str | None = None,
        override_kit_name: str | None = None,
        override_sdk_name: str | None = None,
        override_manifest_target: str | None = None,
    ) -> tuple[bytes, dict[str, bytes]]:
        archive_name = f"hya-{version}-{target}.tar.xz"
        kit_name = override_kit_name or f"hya-abi-v3-kit-{abi_version}-{target}.tar.gz"
        sdk_name = override_sdk_name or f"hya-abi-v3-sdk-{sdk_version}-{target}.tar.gz"
        manifest_name = f"abi-manifest-{target}.json"

        archive_bytes = f"archive-{version}-{target}".encode("utf-8")
        kit_bytes = f"kit-{abi_version}-{target}".encode("utf-8")
        sdk_bytes = WorkflowTests._build_sdk_tar_gz(target, sdk_version=sdk_version)
        manifest_bytes = WorkflowTests._build_abi_manifest_bytes(
            override_manifest_target or target, version=version, abi_version=abi_version
        )

        sha_lines = [
            f"{hashlib.sha256(archive_bytes).hexdigest()}  ./{archive_name}",
            f"{hashlib.sha256(kit_bytes).hexdigest()}  ./{kit_name}",
        ]
        if extra_sha_line is not None:
            sha_lines.append(extra_sha_line)
        abi_lines = [
            f"{hashlib.sha256(sdk_bytes).hexdigest()}  ./{sdk_name}",
            f"{hashlib.sha256(kit_bytes).hexdigest()}  ./{kit_name}",
            f"{hashlib.sha256(manifest_bytes).hexdigest()}  ./{manifest_name}",
        ]

        stored_archive = archive_bytes + b"-tampered" if corrupt_archive_bytes else archive_bytes
        files: dict[str, bytes] = {
            archive_name: stored_archive,
            kit_name: kit_bytes,
            sdk_name: sdk_bytes,
            manifest_name: manifest_bytes,
            f"SHA256SUMS-{target}": ("\n".join(sha_lines) + "\n").encode("utf-8"),
            f"ABI-SDK-SHA256SUMS-{target}": ("\n".join(abi_lines) + "\n").encode("utf-8"),
        }
        if include_provenance:
            prov = {
                "target": target,
                "source_tree_sha": tree_sha,
                "release_workflow_sha256": wf_sha256,
                "release_script_sha256": script_sha256,
                "event_name": event_name,
                "pr_base_sha": pr_base_sha,
            }
            files[f"build-provenance-{target}.json"] = (json.dumps(prov, indent=2, sort_keys=True) + "\n").encode("utf-8")

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            for fname, payload in files.items():
                zf.writestr(fname, payload)
        return buf.getvalue(), files

    def test_release_ci_validate_donor_plan_and_fallback(self) -> None:
        release_ci_path = str(REPO / ".github/scripts/release_ci.py")

        targets = (
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
        )
        routes: dict[str, tuple[int, bytes]] = {}
        get_log: list[str] = []

        def set_json(path: str, payload: object, status: int = 200) -> None:
            routes[path] = (status, json.dumps(payload).encode("utf-8"))

        def set_text(path: str, text: str, status: int = 200) -> None:
            routes[path] = (status, text.encode("utf-8"))

        class MockGitHubHandler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                get_log.append(self.path)
                status, data = routes.get(self.path, (404, b'{"message":"Not Found"}'))
                self.send_response(status)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, format: str, *args: object) -> None:
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockGitHubHandler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            base = f"http://127.0.0.1:{port}"
            sha = "a" * 40
            tree = "b" * 40
            pr_sha = "d" * 40
            pr_base_sha = "f" * 40
            forged_base_sha = "e" * 40
            repo = "chrono-foundry/hya"
            wf_bytes = b"name: release\n# canonical v1\n"
            script_bytes = b"# release_ci canonical v1\n"
            wf_sha256 = hashlib.sha256(wf_bytes).hexdigest()
            script_sha256 = hashlib.sha256(script_bytes).hexdigest()

            def seed_common(version: str = "0.64.0", ci_run_id: int = 4242) -> None:
                routes.clear()
                get_log.clear()
                set_json(f"/repos/{repo}/compare/{sha}...main?per_page=1", {"status": "identical"})
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": ci_run_id,
                                "run_number": 100,
                                "created_at": "2026-05-01T12:00:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                    {"workflow_runs": []},
                )
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                    {
                        "check_runs": [
                            {
                                "name": "ci-gate",
                                "app": {"slug": "github-actions"},
                                "status": "completed",
                                "conclusion": "success",
                                "details_url": f"https://github.com/{repo}/actions/runs/{ci_run_id}/job/9001",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/{ci_run_id}/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "darwin-lint", "conclusion": "success"},
                            {"name": "build-bin", "conclusion": "success"},
                            {"name": "frontend", "conclusion": "success"},
                            {"name": "tui", "conclusion": "skipped"},
                            {"name": "docs", "conclusion": "success"},
                            {"name": "ci-gate", "conclusion": "success"},
                        ]
                    },
                )
                set_json(f"/repos/{repo}/commits/{sha}", {"commit": {"tree": {"sha": tree}}})
                set_text(
                    f"/repos/{repo}/contents/versions.toml?ref={sha}",
                    f'version = "{version}"\nminimum_backend_version = "0.56.0"\nabi_version = "3.0.0"\n',
                )
                set_text(f"/repos/{repo}/contents/Cargo.toml?ref={sha}", f'[workspace.package]\nversion = "{version}"\n')
                set_text(
                    f"/repos/{repo}/contents/crates/hya-backend/Cargo.toml?ref={sha}",
                    '[package]\nname = "hya-backend"\nversion.workspace = true\n',
                )
                set_text(
                    f"/repos/{repo}/contents/crates/hya-bundle-sdk/Cargo.toml?ref={sha}",
                    '[package]\nname = "hya-bundle-sdk"\nversion = "0.1.0"\n',
                )
                set_text(
                    f"/repos/{repo}/contents/packages/hya-tui/frontend-version.ts?ref={sha}",
                    f'export const frontendVersion = "{version}"\nexport const minimumBackendVersion = "0.56.0"\n',
                )
                set_text(f"/repos/{repo}/contents/CHANGELOG.md?ref={sha}", f"# {version}\n\nRelease notes body.\n")
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={sha}"] = (200, wf_bytes)
                routes[f"/repos/{repo}/contents/.github/scripts/release_ci.py?ref={sha}"] = (200, script_bytes)
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (200, wf_bytes)
                routes[f"/repos/{repo}/contents/.github/scripts/release_ci.py?ref={pr_base_sha}"] = (200, script_bytes)
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={forged_base_sha}"] = (200, wf_bytes)
                routes[f"/repos/{repo}/contents/.github/scripts/release_ci.py?ref={forged_base_sha}"] = (200, script_bytes)
                set_json(f"/repos/{repo}/compare/{pr_base_sha}...main?per_page=1", {"status": "ahead"})
                set_json(f"/repos/{repo}/compare/{forged_base_sha}...main?per_page=1", {"status": "ahead"})

            def seed_donor_artifacts(run_id: int, **zip_kwargs: object) -> None:
                arts = []
                zip_kwargs.setdefault("wf_sha256", wf_sha256)
                zip_kwargs.setdefault("script_sha256", script_sha256)
                zip_kwargs.setdefault("tree_sha", tree)
                for t in targets:
                    zbytes, _ = self._build_target_zip(t, **zip_kwargs)
                    dl_path = f"/downloads/run-{run_id}/release-assets-{t}.zip"
                    routes[dl_path] = (200, zbytes)
                    arts.append(
                        {
                            "name": f"release-assets-{t}",
                            "expired": False,
                            "archive_download_url": f"{base}{dl_path}",
                        }
                    )
                set_json(f"/repos/{repo}/actions/runs/{run_id}/artifacts?per_page=30", {"artifacts": arts})

            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = pathlib.Path(tmp)
                env_file = tmp_path / "github_env.txt"
                out_file = tmp_path / "github_output.txt"
                donor_ready = tmp_path / "donor_ready.json"

                # --- Canonical ci.yml + github-actions ci-gate binding ---
                seed_common("0.64.0", ci_run_id=4242)
                val_env = {
                    **os.environ,
                    "GITHUB_API_URL": base,
                    "GITHUB_SERVER_URL": "https://github.com",
                    "GITHUB_REPOSITORY": repo,
                    "GITHUB_SHA": sha,
                    "GITHUB_REF_NAME": "v0.64.0",
                    "GH_TOKEN": "tok",
                    "GITHUB_ENV": str(env_file),
                }
                val_args = [sys.executable, release_ci_path, "validate"]
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                env_txt = env_file.read_text(encoding="utf-8")
                self.assertIn("VERSION=0.64.0", env_txt)
                self.assertIn("ABI_VERSION=3.0.0", env_txt)
                self.assertIn("SDK_VERSION=0.1.0", env_txt)
                self.assertIn(f"TAG_TREE_SHA={tree}", env_txt)
                self.assertIn(f"TAG_WORKFLOW_SHA256={wf_sha256}", env_txt)
                self.assertIn(f"TAG_SCRIPT_SHA256={script_sha256}", env_txt)

                # Failed LATEST canonical ci.yml run + older green ci-gate MUST BE REJECTED.
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 4243,
                                "run_number": 101,
                                "created_at": "2026-05-01T12:10:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "workflow_dispatch",
                                "status": "completed",
                                "conclusion": "failure",
                            },
                        ]
                    },
                )
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("4243", res.stderr)

                # Spoofed non-github-actions ci-gate check-run MUST BE REJECTED.
                seed_common("0.64.0", ci_run_id=4242)
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                    {
                        "check_runs": [
                            {
                                "name": "ci-gate",
                                "app": {"slug": "evil-app"},
                                "status": "completed",
                                "conclusion": "success",
                                "details_url": f"https://github.com/{repo}/actions/runs/4242/job/9001",
                            }
                        ]
                    },
                )
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("ci-gate", res.stderr)

                # Green github-actions ci-gate from a DIFFERENT workflow run ID MUST BE REJECTED.
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                    {
                        "check_runs": [
                            {
                                "name": "ci-gate",
                                "app": {"slug": "github-actions"},
                                "status": "completed",
                                "conclusion": "success",
                                "details_url": f"https://github.com/{repo}/actions/runs/9999/job/1234",
                            }
                        ]
                    },
                )
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("4242", res.stderr)

                # pull_request-only ci.yml run MUST BE REJECTED.
                seed_common("0.64.0", ci_run_id=4242)
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 4242,
                                "run_number": 100,
                                "created_at": "2026-05-01T12:00:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertNotEqual(res.returncode, 0)
                self.assertIn("push/workflow_dispatch", res.stderr)

                # Round-5 Finding 6 PoC (a) in release_ci.py validate:
                # Failed push (`build-bin` failed) + green workflow_dispatch(scope=docs) MUST BE REJECTED!
                seed_common("0.64.0", ci_run_id=4242)
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 4242,
                                "run_number": 100,
                                "created_at": "2026-05-01T12:00:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "failure",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 4244,
                                "run_number": 102,
                                "created_at": "2026-05-01T12:15:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "workflow_dispatch",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                    {
                        "check_runs": [
                            {
                                "name": "ci-gate",
                                "app": {"slug": "github-actions"},
                                "status": "completed",
                                "conclusion": "success",
                                "details_url": f"https://github.com/{repo}/actions/runs/4244/job/9002",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/4242/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "build-bin", "conclusion": "failure"},
                            {"name": "ci-gate", "conclusion": "failure"},
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/4244/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "darwin-lint", "conclusion": "skipped"},
                            {"name": "build-bin", "conclusion": "skipped"},
                            {"name": "frontend", "conclusion": "skipped"},
                            {"name": "tui", "conclusion": "skipped"},
                            {"name": "docs", "conclusion": "success"},
                            {"name": "ci-gate", "conclusion": "success"},
                        ]
                    },
                )
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertNotEqual(res.returncode, 0, "docs-only dispatch must not bypass failed push build-bin")
                self.assertIn("build-bin", res.stderr)

                # Round-5 Finding 6 PoC (b) in release_ci.py validate:
                # Passing push + failed docs dispatch #1 + passing docs dispatch #2 -> ADMITTED!
                seed_common("0.64.0", ci_run_id=4242)
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 4243,
                                "run_number": 101,
                                "created_at": "2026-05-01T12:10:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "workflow_dispatch",
                                "status": "completed",
                                "conclusion": "failure",
                            },
                            {
                                "id": 4244,
                                "run_number": 102,
                                "created_at": "2026-05-01T12:15:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "workflow_dispatch",
                                "status": "completed",
                                "conclusion": "success",
                            },
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100&page=1",
                    {
                        "check_runs": [
                            {
                                "name": "ci-gate",
                                "app": {"slug": "github-actions"},
                                "status": "completed",
                                "conclusion": "success",
                                "details_url": f"https://github.com/{repo}/actions/runs/4244/job/9002",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/4243/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "darwin-lint", "conclusion": "skipped"},
                            {"name": "build-bin", "conclusion": "skipped"},
                            {"name": "frontend", "conclusion": "skipped"},
                            {"name": "tui", "conclusion": "skipped"},
                            {"name": "docs", "conclusion": "failure"},
                            {"name": "ci-gate", "conclusion": "failure"},
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/4244/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "darwin-lint", "conclusion": "skipped"},
                            {"name": "build-bin", "conclusion": "skipped"},
                            {"name": "frontend", "conclusion": "skipped"},
                            {"name": "tui", "conclusion": "skipped"},
                            {"name": "docs", "conclusion": "success"},
                            {"name": "ci-gate", "conclusion": "success"},
                        ]
                    },
                )
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, f"resolved docs dispatch after green push must pass: {res.stderr}")

                # Full workflow_dispatch (scope=all) recovering failed push `build-bin` -> ADMITTED!
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 4242,
                                "run_number": 100,
                                "created_at": "2026-05-01T12:00:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "failure",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/4242/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "build-bin", "conclusion": "failure"},
                            {"name": "ci-gate", "conclusion": "failure"},
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 4244,
                                "run_number": 102,
                                "created_at": "2026-05-01T12:15:00Z",
                                "head_sha": sha,
                                "head_repository": {"full_name": repo},
                                "event": "workflow_dispatch",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                set_json(
                    f"/repos/{repo}/actions/runs/4244/jobs?per_page=100&page=1",
                    {
                        "jobs": [
                            {"name": "changes", "conclusion": "success"},
                            {"name": "darwin-lint", "conclusion": "success"},
                            {"name": "build-bin", "conclusion": "success"},
                            {"name": "frontend", "conclusion": "success"},
                            {"name": "tui", "conclusion": "skipped"},
                            {"name": "docs", "conclusion": "success"},
                            {"name": "ci-gate", "conclusion": "success"},
                        ]
                    },
                )
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)

                # --- Finding 3 PoC 1: build-provenance hashes BOTH release.yml AND release_ci.py ---
                git_repo = tmp_path / "git_repo"
                git_repo.mkdir()
                subprocess.run(["git", "init", "-b", "main"], cwd=git_repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.email", "ci@example.com"], cwd=git_repo, check=True)
                subprocess.run(["git", "config", "user.name", "CI"], cwd=git_repo, check=True)
                (git_repo / ".github/workflows").mkdir(parents=True)
                (git_repo / ".github/scripts").mkdir(parents=True)
                (git_repo / ".github/workflows/release.yml").write_bytes(wf_bytes)
                (git_repo / ".github/scripts/release_ci.py").write_bytes(script_bytes)
                subprocess.run(["git", "add", "."], cwd=git_repo, check=True)
                subprocess.run(["git", "commit", "-m", "chore: init"], cwd=git_repo, check=True, capture_output=True)
                expected_git_tree = subprocess.check_output(
                    ["git", "rev-parse", "HEAD^{tree}"], cwd=git_repo, text=True
                ).strip()
                prov_out = git_repo / "build-provenance-x86_64-unknown-linux-gnu.json"
                prov_res = subprocess.run(
                    [sys.executable, release_ci_path, "build-provenance", str(prov_out), "x86_64-unknown-linux-gnu"],
                    cwd=git_repo,
                    env={
                        **os.environ,
                        "GITHUB_WORKSPACE": str(git_repo),
                        "GITHUB_EVENT_NAME": "pull_request",
                        "PR_BASE_SHA": pr_base_sha,
                    },
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(prov_res.returncode, 0, prov_res.stderr)
                prov_data = json.loads(prov_out.read_text(encoding="utf-8"))
                self.assertEqual(
                    prov_data,
                    {
                        "target": "x86_64-unknown-linux-gnu",
                        "source_tree_sha": expected_git_tree,
                        "release_workflow_sha256": wf_sha256,
                        "release_script_sha256": script_sha256,
                        "event_name": "pull_request",
                        "pr_base_sha": pr_base_sha,
                    },
                )

                donor_env = {
                    **os.environ,
                    "GITHUB_API_URL": base,
                    "GITHUB_REPOSITORY": repo,
                    "GITHUB_SHA": sha,
                    "VERSION": "0.64.0",
                    "ABI_VERSION": "3.0.0",
                    "SDK_VERSION": "0.1.0",
                    "TAG_TREE_SHA": tree,
                    "TAG_WORKFLOW_SHA256": wf_sha256,
                    "TAG_SCRIPT_SHA256": script_sha256,
                    "GITHUB_RUN_ID": "999",
                    "GH_TOKEN": "tok",
                    "DONOR_POLL_TIMEOUT_SECONDS": "1",
                    "DONOR_POLL_INTERVAL_SECONDS": "0.05",
                }
                plan_env = {
                    **os.environ,
                    "GITHUB_API_URL": base,
                    "GITHUB_REPOSITORY": repo,
                    "GITHUB_RUN_ID": "999",
                    "CHECK_SHA": sha,
                    "EVENT_NAME": "push",
                    "PUSH_BEFORE": "c" * 40,
                    "GH_TOKEN": "tok",
                    "GITHUB_OUTPUT": str(out_file),
                }

                # --- Finding 3 PoC 2: PR donor with NO independent GitHub API base.sha is REJECTED ---
                seed_common("0.64.0")
                set_json(f"/repos/{repo}/commits/{pr_sha}", {"commit": {"tree": {"sha": tree}}})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&status=completed&per_page=100", {"workflow_runs": []})
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 501,
                                "head_sha": pr_sha,
                                "head_branch": "release/v0.64.0",
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                                "pull_requests": [],
                            }
                        ]
                    },
                )
                set_json(f"/repos/{repo}/commits/{pr_sha}/pulls", [])
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&per_page=30", {"workflow_runs": []})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?per_page=100", {"workflow_runs": []})
                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=pr_base_sha)

                if donor_ready.exists():
                    donor_ready.unlink()
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "PR donor without independent GitHub API base.sha must be rejected")

                # --- Finding 3 PoC 3: Forged provenance pr_base_sha != authoritative run.pull_requests[].base.sha REJECTED ---
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 501,
                                "head_sha": pr_sha,
                                "head_branch": "release/v0.64.0",
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                                "pull_requests": [
                                    {
                                        "head": {"sha": pr_sha},
                                        "base": {
                                            "ref": "main",
                                            "sha": pr_base_sha,
                                            "repo": {"full_name": repo},
                                        },
                                    }
                                ],
                            }
                        ]
                    },
                )
                # Provenance lies and claims forged_base_sha instead of authoritative pr_base_sha!
                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=forged_base_sha)
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "forged provenance pr_base_sha must be rejected")

                # plan must also reject forged pr_base_sha (mode=prebuild, not skip).
                set_json(f"/repos/{repo}/git/ref/tags/v0.64.0", [{"ref": "refs/tags/v0.64.0-rc.1"}])
                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, release_ci_path, "plan"], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=prebuild", out_file.read_text(encoding="utf-8"))

                # --- Finding 3 PoC 4: release_ci.py mismatch at pr_base_sha OR in provenance is REJECTED ---
                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=pr_base_sha)
                routes[f"/repos/{repo}/contents/.github/scripts/release_ci.py?ref={pr_base_sha}"] = (
                    200,
                    b"# OLD RELEASE SCRIPT AT PR BASE\n",
                )
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "PR donor with mismatched release_ci.py at base must be rejected")
                routes[f"/repos/{repo}/contents/.github/scripts/release_ci.py?ref={pr_base_sha}"] = (200, script_bytes)

                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=pr_base_sha, script_sha256="0" * 64)
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "donor with mismatched release_script_sha256 must be rejected")

                # PR donor with mismatched release.yml at pr_base_sha or diverged pr_base_sha -> REJECTED.
                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=pr_base_sha)
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (200, b"# OLD WF\n")
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists())
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (200, wf_bytes)

                set_json(f"/repos/{repo}/compare/{pr_base_sha}...main?per_page=1", {"status": "diverged"})
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists())
                set_json(f"/repos/{repo}/compare/{pr_base_sha}...main?per_page=1", {"status": "ahead"})

                # --- Round-3 Finding 6 PoC: Empty or ambiguous run.pull_requests -> clean donor miss (NO /commits/<sha>/pulls fallback!) ---
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 501,
                                "head_sha": pr_sha,
                                "head_branch": "release/v0.64.0",
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                                "pull_requests": [],
                            }
                        ]
                    },
                )
                # Even if /commits/<pr_sha>/pulls would return a matching PR, release_ci.py MUST NOT call or trust it!
                set_json(
                    f"/repos/{repo}/commits/{pr_sha}/pulls",
                    [
                        {
                            "head": {"sha": pr_sha},
                            "base": {
                                "ref": "main",
                                "sha": pr_base_sha,
                                "repo": {"full_name": repo},
                            },
                        }
                    ],
                )
                get_log.clear()
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "empty run.pull_requests MUST cause a clean donor miss")
                self.assertFalse(
                    any("/pulls" in p for p in get_log),
                    f"must never fall back to /commits/<sha>/pulls: {get_log}",
                )

                # Ambiguous run.pull_requests (2 matching same-repo main entries) -> clean donor miss!
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 501,
                                "head_sha": pr_sha,
                                "head_branch": "release/v0.64.0",
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                                "pull_requests": [
                                    {
                                        "head": {"sha": pr_sha},
                                        "base": {"ref": "main", "sha": pr_base_sha, "repo": {"full_name": repo}},
                                    },
                                    {
                                        "head": {"sha": pr_sha},
                                        "base": {"ref": "main", "sha": forged_base_sha, "repo": {"full_name": repo}},
                                    },
                                ],
                            }
                        ]
                    },
                )
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "ambiguous run.pull_requests MUST cause a clean donor miss")

                # Single unambiguous run.pull_requests entry matching pr_base_sha -> verified donor hit!
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 501,
                                "head_sha": pr_sha,
                                "head_branch": "release/v0.64.0",
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                                "pull_requests": [
                                    {
                                        "head": {"sha": pr_sha},
                                        "base": {
                                            "ref": "main",
                                            "sha": pr_base_sha,
                                            "repo": {"full_name": repo},
                                        },
                                    }
                                ],
                            }
                        ]
                    },
                )
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(donor_ready.exists(), "PR donor with unambiguous run.pull_requests must succeed")
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 501)
                dist_files = sorted(os.listdir(tmp_path / "dist"))
                self.assertEqual(len(dist_files), 14, dist_files)
                self.assertFalse(any("build-provenance" in f for f in dist_files), dist_files)
                self.assertEqual(len((tmp_path / "dist/SHA256SUMS").read_text(encoding="utf-8").splitlines()), 6)
                self.assertEqual(len((tmp_path / "dist/ABI-SDK-SHA256SUMS").read_text(encoding="utf-8").splitlines()), 9)

                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, release_ci_path, "plan"], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=skip", out_file.read_text(encoding="utf-8"))

                # Orphaned PR commit returning HTTP 422 in plan must NOT crash plan!
                orphan_sha = "9" * 40
                set_json(
                    f"/repos/{repo}/commits/{orphan_sha}",
                    {"message": f"No commit found for SHA: {orphan_sha}", "status": "422"},
                    status=422,
                )
                seed_donor_artifacts(888, event_name="pull_request", pr_base_sha=pr_base_sha)
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 888,
                                "head_sha": orphan_sha,
                                "head_branch": "release/orphaned",
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, release_ci_path, "plan"], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, f"HTTP 422 on orphaned donor commit must not crash plan: {res.stderr}")
                self.assertIn("mode=prebuild", out_file.read_text(encoding="utf-8"))

                # When exact tag already exists: Cargo.lock change -> warm-cache; docs-only -> skip.
                set_json(f"/repos/{repo}/git/ref/tags/v0.64.0", {"ref": "refs/tags/v0.64.0"})
                set_json(f"/repos/{repo}/compare/{'c' * 40}...{sha}", {"files": [{"filename": "Cargo.lock"}]})
                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, release_ci_path, "plan"], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=warm-cache", out_file.read_text(encoding="utf-8"))
                set_json(f"/repos/{repo}/compare/{'c' * 40}...{sha}", {"files": [{"filename": "docs/guide/intro.md"}]})
                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, release_ci_path, "plan"], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=skip", out_file.read_text(encoding="utf-8"))

                # Fallback prepare verifies exact 14 files and fails fatally on corruption.
                fb_dir = tmp_path / "fallback_case"
                fb_dir.mkdir()
                for t in targets:
                    _, files = self._build_target_zip(t, wf_sha256=wf_sha256, script_sha256=script_sha256, tree_sha=tree)
                    tdir = fb_dir / "artifacts" / f"release-assets-{t}"
                    tdir.mkdir(parents=True)
                    for fname, payload in files.items():
                        (tdir / fname).write_bytes(payload)
                meta_env = fb_dir / "meta.env"
                fb_env = {
                    **os.environ,
                    "GITHUB_API_URL": base,
                    "GITHUB_REPOSITORY": repo,
                    "GITHUB_SHA": sha,
                    "GH_TOKEN": "tok",
                }
                res = subprocess.run(
                    [sys.executable, release_ci_path, "fallback-prepare", "0.64.0", str(meta_env)],
                    cwd=fb_dir,
                    env=fb_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                fb_dist = sorted(os.listdir(fb_dir / "dist"))
                self.assertEqual(len(fb_dist), 14, fb_dist)
                self.assertFalse(any("build-provenance" in f for f in fb_dist))

                corrupt_target = fb_dir / "artifacts/release-assets-x86_64-unknown-linux-gnu/hya-0.64.0-x86_64-unknown-linux-gnu.tar.xz"
                corrupt_target.write_bytes(corrupt_target.read_bytes() + b"X")
                res = subprocess.run(
                    [sys.executable, release_ci_path, "fallback-prepare", "0.64.0", str(meta_env)],
                    cwd=fb_dir,
                    env=fb_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(res.returncode, 0, "corrupted fallback archive must fail fatally")
                self.assertIn("digest mismatch", res.stderr)

                # Round-4 Finding 5 PoC (pre-sign): transposed Darwin/Linux abi-manifest-<target>.json
                # even with valid ABI-SDK-SHA256SUMS MUST fail fallback-prepare before signing!
                fb_swap_dir = tmp_path / "fallback_swap_case"
                fb_swap_dir.mkdir()
                swap_map = {
                    "x86_64-unknown-linux-gnu": "aarch64-apple-darwin",
                    "aarch64-apple-darwin": "x86_64-unknown-linux-gnu",
                    "aarch64-unknown-linux-gnu": "aarch64-unknown-linux-gnu",
                }
                for t in targets:
                    _, files = self._build_target_zip(
                        t,
                        wf_sha256=wf_sha256,
                        script_sha256=script_sha256,
                        tree_sha=tree,
                        override_manifest_target=swap_map[t],
                    )
                    tdir = fb_swap_dir / "artifacts" / f"release-assets-{t}"
                    tdir.mkdir(parents=True)
                    for fname, payload in files.items():
                        (tdir / fname).write_bytes(payload)
                res = subprocess.run(
                    [sys.executable, release_ci_path, "fallback-prepare", "0.64.0", str(fb_swap_dir / "meta.env")],
                    cwd=fb_swap_dir,
                    env=fb_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(res.returncode, 0, "transposed standalone abi-manifest target must fail pre-sign check")
                self.assertIn("target", res.stderr)

                # Non-producer active runs & HTTP 410 Gone donor fallback & page-2 squash-merge discovery.
                seed_common("0.64.0")
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&status=completed&per_page=100",
                    {
                        "workflow_runs": [
                            {
                                "id": 701,
                                "head_sha": sha,
                                "head_branch": "main",
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "success",
                            },
                            {
                                "id": 702,
                                "head_sha": sha,
                                "head_branch": "main",
                                "head_repository": {"full_name": repo},
                                "event": "schedule",
                                "status": "completed",
                                "conclusion": "success",
                            },
                        ]
                    },
                )
                seed_donor_artifacts(701, event_name="push")
                routes["/downloads/run-701/release-assets-aarch64-apple-darwin.zip"] = (410, b'{"message":"Gone"}')
                seed_donor_artifacts(702, event_name="schedule")
                if donor_ready.exists():
                    donor_ready.unlink()
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 702)

                # Exact-SHA hit makes ZERO commits/<sha> and ZERO paginated runs calls.
                seed_common("0.64.0")
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&status=completed&per_page=100",
                    {
                        "workflow_runs": [
                            {
                                "id": 750,
                                "head_sha": sha,
                                "head_branch": "main",
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                seed_donor_artifacts(750, event_name="push")
                get_log.clear()
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 750)
                self.assertFalse(any("/commits/" in p for p in get_log), get_log)
                self.assertFalse(any("&page=" in p for p in get_log), get_log)

                # Squash-merge PR donor on page 2 beyond 35 distinct SHAs is discovered via run.pull_requests!
                donor_ready.unlink()
                seed_common("0.64.0")
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&status=completed&per_page=100", {"workflow_runs": []})
                page1_runs = []
                for idx in range(100):
                    dummy_sha = f"{idx:040x}"
                    rid = 8000 + idx
                    page1_runs.append(
                        {
                            "id": rid,
                            "head_sha": dummy_sha,
                            "head_branch": "main",
                            "head_repository": {"full_name": repo},
                            "event": "push",
                            "status": "completed",
                            "conclusion": "success",
                        }
                    )
                    if idx < 35:
                        set_json(f"/repos/{repo}/commits/{dummy_sha}", {"commit": {"tree": {"sha": f"{idx + 1:040x}"}}})
                        seed_donor_artifacts(rid, event_name="push")
                    else:
                        set_json(f"/repos/{repo}/actions/runs/{rid}/artifacts?per_page=30", {"artifacts": []})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1", {"workflow_runs": page1_runs})
                set_json(f"/repos/{repo}/commits/{pr_sha}", {"commit": {"tree": {"sha": tree}}})
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=2",
                    {
                        "workflow_runs": [
                            {
                                "id": 9001,
                                "head_sha": pr_sha,
                                "head_branch": "release/v0.64.0",
                                "head_repository": {"full_name": repo},
                                "event": "pull_request",
                                "status": "completed",
                                "conclusion": "success",
                                "pull_requests": [
                                    {
                                        "head": {"sha": pr_sha},
                                        "base": {"ref": "main", "sha": pr_base_sha, "repo": {"full_name": repo}},
                                    }
                                ],
                            }
                        ]
                    },
                )
                seed_donor_artifacts(9001, event_name="pull_request", pr_base_sha=pr_base_sha)
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 9001)

                # Round-6 Finding 2 PoC: `--max-wait-seconds 0` in `fast-release` returns immediately
                # without polling while accurately reporting `active_donor=true` vs `active_donor=false`
                # in GITHUB_OUTPUT, AND `await-donor` mode resolves metadata via contents:read without
                # needing pre-set VERSION/TAG_TREE_SHA env vars!
                donor_ready.unlink()
                seed_common("0.64.0")
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&status=completed&per_page=100", {"workflow_runs": []})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1", {"workflow_runs": []})
                active_run = {
                    "id": 9100,
                    "head_sha": sha,
                    "head_branch": "main",
                    "head_repository": {"full_name": repo},
                    "event": "push",
                    "status": "in_progress",
                    "conclusion": None,
                }
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&per_page=30", {"workflow_runs": [active_run]})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?per_page=100", {"workflow_runs": [active_run]})
                set_json(
                    f"/repos/{repo}/actions/runs/9100/jobs?per_page=100",
                    {
                        "jobs": [
                            {"name": "plan release build", "status": "completed", "conclusion": "success", "steps": []},
                            {
                                "name": "build x86_64-unknown-linux-gnu",
                                "status": "in_progress",
                                "conclusion": None,
                                "steps": [{"name": "Mode prebuild", "status": "completed", "conclusion": "success"}],
                            },
                        ]
                    },
                )
                gh_out = tmp_path / "donor_gh_output.txt"
                gh_out.write_text("", encoding="utf-8")
                t0 = time.monotonic()
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready), "--max-wait-seconds", "0"],
                    cwd=tmp,
                    env={**donor_env, "GITHUB_OUTPUT": str(gh_out), "DONOR_POLL_TIMEOUT_SECONDS": "60"},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                elapsed = time.monotonic() - t0
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertLess(elapsed, 5.0, f"--max-wait-seconds 0 must never sleep/poll: elapsed={elapsed:.2f}s")
                self.assertFalse(donor_ready.exists())
                out_text = gh_out.read_text(encoding="utf-8")
                self.assertIn("donor_ready=false\n", out_text)
                self.assertIn("active_donor=true\n", out_text)

                # With NO active eligible producer (e.g. warm-cache run where Mode prebuild was skipped) -> active_donor=false!
                set_json(
                    f"/repos/{repo}/actions/runs/9100/jobs?per_page=100",
                    {
                        "jobs": [
                            {"name": "plan release build", "status": "completed", "conclusion": "success", "steps": []},
                            {
                                "name": "build x86_64-unknown-linux-gnu",
                                "status": "in_progress",
                                "conclusion": None,
                                "steps": [{"name": "Mode prebuild", "status": "completed", "conclusion": "skipped"}],
                            },
                        ]
                    },
                )
                gh_out.write_text("", encoding="utf-8")
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready), "--max-wait-seconds", "0"],
                    cwd=tmp,
                    env={**donor_env, "GITHUB_OUTPUT": str(gh_out)},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                out_text = gh_out.read_text(encoding="utf-8")
                self.assertIn("donor_ready=false\n", out_text)
                self.assertIn("active_donor=false\n", out_text)

                # `await-donor` mode (no VERSION/ABI_VERSION/TAG_TREE_SHA env vars) resolves metadata via contents:read!
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&status=completed&per_page=100",
                    {
                        "workflow_runs": [
                            {
                                "id": 9101,
                                "head_sha": sha,
                                "head_branch": "main",
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                seed_donor_artifacts(9101, event_name="push")
                gh_out.write_text("", encoding="utf-8")
                await_env = {
                    **os.environ,
                    "GITHUB_API_URL": base,
                    "GITHUB_REPOSITORY": repo,
                    "GITHUB_REF_NAME": "v0.64.0",
                    "GITHUB_SHA": sha,
                    "GITHUB_RUN_ID": "999999",
                    "GH_TOKEN": "tok",
                    "GITHUB_OUTPUT": str(gh_out),
                }
                for k in ("VERSION", "ABI_VERSION", "SDK_VERSION", "TAG_TREE_SHA", "TAG_WORKFLOW_SHA256", "TAG_SCRIPT_SHA256"):
                    await_env.pop(k, None)
                res = subprocess.run(
                    [sys.executable, release_ci_path, "donor-acquire", str(donor_ready), "--max-wait-seconds", "2"],
                    cwd=tmp,
                    env=await_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(donor_ready.exists())
                self.assertIn("donor_ready=true\n", gh_out.read_text(encoding="utf-8"))
        finally:
            server.shutdown()
            server.server_close()

    def test_release_publisher_draft_atomic_noop_and_semver_latest(self) -> None:
        """Findings 2, 5, 6, 7 PoCs: crypto health check, safe repair, peeled tag guard, O(1) lookup, semver latest."""
        release_ci_path = str(REPO / ".github/scripts/release_ci.py")
        repo = "chrono-foundry/hya"
        targets = (
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
        )
        commit_sha = "a" * 40
        annot_tag_sha = "7" * 40

        state: dict[str, Any] = {
            "releases": [],
            "asset_bytes": {},
            "next_release_id": 100,
            "next_asset_id": 1000,
            "mutations": [],
            "get_paths": [],
            "upload_order": [],
            "fail_upload_name": None,
            "fail_asset_download_status": None,
            "fail_promote_status": None,
            "force_patch_draft": None,
            "latest_release_id": None,
            "tags": {},
            "tag_objects": {annot_tag_sha: {"object": {"type": "commit", "sha": commit_sha}}},
            "contents": {},
            "on_get_release_id": None,
            "on_before_patch": None,
            "on_after_list_releases": None,
        }
        lock = threading.Lock()

        def current_latest_release() -> dict[str, Any] | None:
            if state["latest_release_id"] is not None:
                found = next(
                    (
                        r
                        for r in state["releases"]
                        if r["id"] == state["latest_release_id"]
                        and not r.get("draft")
                        and not r.get("prerelease")
                    ),
                    None,
                )
                if found is not None:
                    return found
            stable = []
            for r in state["releases"]:
                if r.get("draft") or r.get("prerelease"):
                    continue
                m = re.fullmatch(r"v(\d+)\.(\d+)\.(\d+)", r.get("tag_name") or "")
                if m:
                    stable.append((tuple(int(p) for p in m.groups()), r))
            if not stable:
                return None
            return max(stable, key=lambda item: item[0])[1]

        class MockReleaseHandler(http.server.BaseHTTPRequestHandler):
            def _send_json(self, status: int, payload: object) -> None:
                data = json.dumps(payload).encode("utf-8") if payload is not None else b""
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                if data:
                    self.wfile.write(data)

            def _send_bytes(self, status: int, data: bytes) -> None:
                self.send_response(status)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                qs = urllib.parse.parse_qs(parsed.query)
                with lock:
                    state["get_paths"].append(self.path)
                    if parsed.path == f"/repos/{repo}/releases":
                        page = int(qs.get("page", ["1"])[0])
                        per_page = int(qs.get("per_page", ["100"])[0])
                        start = (page - 1) * per_page
                        payload = list(state["releases"][start : start + per_page])
                        cb = state["on_after_list_releases"]
                        if cb is not None:
                            cb(page)
                        self._send_json(200, payload)
                        return
                    if parsed.path.startswith(f"/repos/{repo}/contents/"):
                        raw_content = state["contents"].get(self.path)
                        if raw_content is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_bytes(200, raw_content)
                        return
                    if parsed.path == f"/repos/{repo}/releases/latest":
                        lat = current_latest_release()
                        if lat is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_json(200, lat)
                        return
                    m_tag_rel = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/tags/(.+)", parsed.path)
                    if m_tag_rel:
                        tname = urllib.parse.unquote(m_tag_rel.group(1))
                        rel = next((r for r in state["releases"] if r["tag_name"] == tname and r["draft"] is False), None)
                        if rel is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_json(200, rel)
                        return
                    m_asset = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/assets/(\d+)", parsed.path)
                    if m_asset:
                        if state["fail_asset_download_status"] is not None:
                            self._send_json(state["fail_asset_download_status"], {"message": "Service Unavailable"})
                            return
                        aid = int(m_asset.group(1))
                        raw = state["asset_bytes"].get(aid)
                        if raw is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_bytes(200, raw)
                        return
                    m_rel = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/(\d+)", parsed.path)
                    if m_rel:
                        rid = int(m_rel.group(1))
                        cb = state["on_get_release_id"]
                        if cb is not None:
                            cb(rid)
                        rel = next((r for r in state["releases"] if r["id"] == rid), None)
                        if rel is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_json(200, rel)
                        return
                    m_git_ref = re.fullmatch(rf"/repos/{re.escape(repo)}/git/ref/tags/(.+)", parsed.path)
                    if m_git_ref:
                        tname = urllib.parse.unquote(m_git_ref.group(1))
                        ref_val = state["tags"].get(tname)
                        if ref_val is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_json(200, ref_val)
                        return
                    m_git_tag = re.fullmatch(rf"/repos/{re.escape(repo)}/git/tags/([0-9a-fA-F]+)", parsed.path)
                    if m_git_tag:
                        tobj = state["tag_objects"].get(m_git_tag.group(1))
                        if tobj is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_json(200, tobj)
                        return
                self._send_json(404, {"message": "Not Found"})

            def do_POST(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                length = int(self.headers.get("Content-Length", "0"))
                body = self.rfile.read(length)
                with lock:
                    if parsed.path == f"/repos/{repo}/releases":
                        req = json.loads(body.decode("utf-8"))
                        rid = state["next_release_id"]
                        state["next_release_id"] += 1
                        rel = {
                            "id": rid,
                            "tag_name": req["tag_name"],
                            "name": req["name"],
                            "body": req["body"],
                            "draft": bool(req.get("draft", False)),
                            "prerelease": bool(req.get("prerelease", False)),
                            "upload_url": f"http://127.0.0.1:{self.server.server_address[1]}/uploads/repos/{repo}/releases/{rid}/assets{{?name,label}}",
                            "assets": [],
                        }
                        # Newest releases appear at top (matches GitHub API ordering).
                        state["releases"].insert(0, rel)
                        state["mutations"].append(("POST", parsed.path, req))
                        self._send_json(201, rel)
                        return
                    m = re.fullmatch(rf"/uploads/repos/{re.escape(repo)}/releases/(\d+)/assets", parsed.path)
                    if m:
                        rid = int(m.group(1))
                        name = urllib.parse.parse_qs(parsed.query).get("name", [""])[0]
                        if state["fail_upload_name"] == name:
                            self._send_json(500, {"message": "simulated upload failure"})
                            return
                        rel = next((r for r in state["releases"] if r["id"] == rid), None)
                        if rel is None:
                            self._send_json(404, {"message": "Not Found"})
                            return
                        aid = state["next_asset_id"]
                        state["next_asset_id"] += 1
                        asset = {
                            "id": aid,
                            "name": name,
                            "state": "uploaded",
                            "size": len(body),
                            "digest": f"sha256:{hashlib.sha256(body).hexdigest()}",
                            "url": f"http://127.0.0.1:{self.server.server_address[1]}/repos/{repo}/releases/assets/{aid}",
                        }
                        state["asset_bytes"][aid] = body
                        rel["assets"].append(asset)
                        state["upload_order"].append(name)
                        state["mutations"].append(("UPLOAD", name, len(body)))
                        self._send_json(201, asset)
                        return
                self._send_json(404, {"message": "Not Found"})

            def do_PATCH(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                length = int(self.headers.get("Content-Length", "0"))
                req = json.loads(self.rfile.read(length).decode("utf-8"))
                with lock:
                    m = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/(\d+)", parsed.path)
                    if m:
                        rid = int(m.group(1))
                        cb = state["on_before_patch"]
                        if cb is not None:
                            cb(rid, req)
                        if req == {"make_latest": "true"} and state["fail_promote_status"] is not None:
                            self._send_json(state["fail_promote_status"], {"message": "Service Unavailable"})
                            return
                        rel = next((r for r in state["releases"] if r["id"] == rid), None)
                        if rel is None:
                            self._send_json(404, {"message": "Not Found"})
                            return
                        new_draft = (
                            state["force_patch_draft"]
                            if state["force_patch_draft"] is not None and "draft" in req
                            else req.get("draft", rel["draft"])
                        )
                        if rel["draft"] is True and new_draft is False:
                            conflict = next(
                                (
                                    r
                                    for r in state["releases"]
                                    if r["id"] != rid
                                    and r["tag_name"] == req.get("tag_name", rel["tag_name"])
                                    and r["draft"] is False
                                ),
                                None,
                            )
                            if conflict is not None:
                                self._send_json(
                                    422,
                                    {
                                        "message": "Validation Failed",
                                        "errors": [{"resource": "Release", "code": "already_exists", "field": "tag_name"}],
                                    },
                                )
                                return
                        rel.update(
                            {
                                "name": req.get("name", rel.get("name", rel["tag_name"])),
                                "body": req.get("body", rel.get("body", "")),
                                "draft": new_draft,
                                "prerelease": req.get("prerelease", rel["prerelease"]),
                                "make_latest": req.get("make_latest", rel.get("make_latest")),
                            }
                        )
                        if not rel["draft"] and not rel["prerelease"] and req.get("make_latest") == "true":
                            state["latest_release_id"] = rid
                        state["mutations"].append(("PATCH", parsed.path, req))
                        self._send_json(200, rel)
                        return
                self._send_json(404, {"message": "Not Found"})

            def do_DELETE(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                with lock:
                    m_asset = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/assets/(\d+)", parsed.path)
                    if m_asset:
                        aid = int(m_asset.group(1))
                        deleted_name = ""
                        for rel in state["releases"]:
                            for a in rel["assets"]:
                                if a["id"] == aid:
                                    deleted_name = a["name"]
                            rel["assets"] = [a for a in rel["assets"] if a["id"] != aid]
                        state["asset_bytes"].pop(aid, None)
                        state["mutations"].append(("DELETE_ASSET", deleted_name, aid))
                        self.send_response(204)
                        self.end_headers()
                        return
                    m_rel = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/(\d+)", parsed.path)
                    if m_rel:
                        rid = int(m_rel.group(1))
                        state["releases"] = [r for r in state["releases"] if r["id"] != rid]
                        state["mutations"].append(("DELETE_RELEASE", parsed.path, rid))
                        self.send_response(204)
                        self.end_headers()
                        return
                self._send_json(404, {"message": "Not Found"})

            def log_message(self, format: str, *args: object) -> None:
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), MockReleaseHandler)
        port = server.server_address[1]
        base = f"http://127.0.0.1:{port}"
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = pathlib.Path(tmp)
                ca_dir = tmp_path / "ca"
                ca_dir.mkdir()
                signer_cache: dict[str, tuple[pathlib.Path, pathlib.Path, bytes]] = {}

                def get_signer(version: str, *, sha_val: str = commit_sha) -> tuple[pathlib.Path, pathlib.Path, bytes]:
                    tag = f"v{version}"
                    key = f"{tag}:{sha_val}"
                    if key not in signer_cache:
                        signer_cache[key] = self._create_synthetic_fulcio_ca(
                            ca_dir, repo=repo, tag=tag, commit_sha=sha_val, suffix=sha_val[:8]
                        )
                    return signer_cache[key]

                def register_tag(version: str, *, annotated: bool = False, sha_val: str = commit_sha) -> None:
                    tag = f"v{version}"
                    if annotated:
                        state["tags"][tag] = {"ref": f"refs/tags/{tag}", "object": {"type": "tag", "sha": annot_tag_sha}}
                    else:
                        state["tags"][tag] = {"ref": f"refs/tags/{tag}", "object": {"type": "commit", "sha": sha_val}}

                def seed_dist(
                    dist_dir: pathlib.Path,
                    version: str,
                    *,
                    salt: str = "v1",
                    abi_version: str = "3.0.0",
                    sdk_version: str = "0.1.0",
                    sha_val: str = commit_sha,
                ) -> pathlib.Path:
                    ca_pem, leaf_key, leaf_der = get_signer(version, sha_val=sha_val)
                    dist_dir.mkdir(parents=True, exist_ok=True)
                    sha_lines = []
                    abi_lines = []
                    to_sign = []
                    for t in targets:
                        archive = f"hya-{version}-{t}.tar.xz"
                        kit = f"hya-abi-v3-kit-{abi_version}-{t}.tar.gz"
                        sdk = f"hya-abi-v3-sdk-{sdk_version}-{t}.tar.gz"
                        manifest = f"abi-manifest-{t}.json"
                        a_bytes = f"archive:{version}:{t}:{salt}".encode("utf-8")
                        k_bytes = f"kit:{abi_version}:{t}:{salt}".encode("utf-8")
                        s_bytes = self._build_sdk_tar_gz(t, sdk_version=sdk_version, salt=salt)
                        m_bytes = self._build_abi_manifest_bytes(t, version=version, abi_version=abi_version)
                        (dist_dir / archive).write_bytes(a_bytes)
                        (dist_dir / kit).write_bytes(k_bytes)
                        (dist_dir / sdk).write_bytes(s_bytes)
                        (dist_dir / manifest).write_bytes(m_bytes)
                        sha_lines.append(f"{hashlib.sha256(a_bytes).hexdigest()}  ./{archive}")
                        sha_lines.append(f"{hashlib.sha256(k_bytes).hexdigest()}  ./{kit}")
                        abi_lines.append(f"{hashlib.sha256(s_bytes).hexdigest()}  ./{sdk}")
                        abi_lines.append(f"{hashlib.sha256(k_bytes).hexdigest()}  ./{kit}")
                        abi_lines.append(f"{hashlib.sha256(m_bytes).hexdigest()}  ./{manifest}")
                        to_sign.extend([kit, sdk])

                    sums_bytes = ("\n".join(sha_lines) + "\n").encode("utf-8")
                    abi_sums_bytes = ("\n".join(abi_lines) + "\n").encode("utf-8")
                    (dist_dir / "SHA256SUMS").write_bytes(sums_bytes)
                    (dist_dir / "ABI-SDK-SHA256SUMS").write_bytes(abi_sums_bytes)
                    for fname in ["SHA256SUMS", *to_sign]:
                        bundle_bytes = self._sign_synthetic_bundle(leaf_key, leaf_der, (dist_dir / fname).read_bytes())
                        (dist_dir / f"{fname}.sigstore.json").write_bytes(bundle_bytes)
                    return ca_pem

                def run_cmd(
                    workdir: pathlib.Path,
                    *,
                    version: str,
                    subcmd_args: list[str],
                    ca_pem: pathlib.Path | None = None,
                    sha_override: str | None = None,
                ) -> subprocess.CompletedProcess[str]:
                    env = {
                        **os.environ,
                        "GITHUB_API_URL": base,
                        "GITHUB_SERVER_URL": "https://github.com",
                        "GITHUB_REPOSITORY": repo,
                        "GITHUB_REF_NAME": f"v{version}",
                        "GITHUB_SHA": sha_override or commit_sha,
                        "VERSION": version,
                        "ABI_VERSION": "3.0.0",
                        "SDK_VERSION": "0.1.0",
                        "GH_TOKEN": "tok",
                        "UPLOAD_RETRY_SLEEP_SECONDS": "0.01",
                        "RELEASE_CI_SKIP_COSIGN_VERIFY": "1",
                    }
                    if ca_pem is not None:
                        env["HYA_SIGSTORE_CA_BUNDLE"] = str(ca_pem)
                    return subprocess.run(
                        [sys.executable, release_ci_path, *subcmd_args],
                        cwd=workdir,
                        env=env,
                        capture_output=True,
                        text=True,
                        check=False,
                    )

                (tmp_path / "RELEASE_NOTES.md").write_text("# 0.64.0\n\nNotes.\n", encoding="utf-8")
                ca_064 = seed_dist(tmp_path / "dist", "0.64.0", salt="build-1")
                register_tag("0.64.0", annotated=True)  # Finding 6: annotated tag peel -> commit!

                # Seed 75 older published releases (simulating real repo with 71+ releases!).
                state["releases"] = [
                    {"id": 10, "tag_name": "v0.63.0", "draft": False, "prerelease": False, "assets": []},
                    {"id": 11, "tag_name": "v0.65.0-rc.1", "draft": False, "prerelease": True, "assets": []},
                ] + [
                    {"id": 500 + i, "tag_name": f"v0.1.{i}", "draft": False, "prerelease": False, "assets": []}
                    for i in range(75)
                ]
                state["latest_release_id"] = 10

                # 1. Finding 7 PoC: check-existing on fresh tag makes ONLY 1 API call (GET /releases/tags/v0.64.0 -> 404).
                state["get_paths"].clear()
                noop_marker = tmp_path / "noop.txt"
                res = run_cmd(tmp_path, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(noop_marker.exists())
                self.assertEqual(state["get_paths"], [f"/repos/{repo}/releases/tags/v0.64.0"])

                # 2. Fresh stable publish: annotated tag peels to commit_sha, creates draft first,
                #    uploads in 3 strict phases (7 .sigstore.json -> 12 payloads -> 2 SHA256SUMS),
                #    does NOT paginate page 2 of /releases, publishes draft=false make_latest="false",
                #    then promotes self_release_id to latest.
                #    Also test Round-5 Finding 1: HTTP 503 on promote_latest_release exits non-zero,
                #    and check-existing / publish retry completes latest promotion!
                state["get_paths"].clear()
                state["mutations"].clear()
                state["upload_order"].clear()
                state["fail_promote_status"] = 503
                res = run_cmd(tmp_path, version="0.64.0", subcmd_args=["publish"], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "HTTP 503 during promote_latest_release must exit non-zero")
                self.assertEqual(state["latest_release_id"], 10, "latest must remain v0.63.0 while promote fails with 503")
                self.assertFalse(
                    any("page=2" in p for p in state["get_paths"]),
                    f"fresh-tag publish must not paginate page 2+: {state['get_paths']}",
                )
                self.assertIn(f"/repos/{repo}/releases/latest", state["get_paths"])
                self.assertIn(f"/repos/{repo}/git/tags/{annot_tag_sha}", state["get_paths"])
                post_call = next(m for m in state["mutations"] if m[0] == "POST")
                self.assertTrue(post_call[2]["draft"], "new release must be created as draft=true first")
                self.assertEqual(len(state["upload_order"]), 21)
                sig_indices = [i for i, n in enumerate(state["upload_order"]) if n.endswith(".sigstore.json")]
                checksum_indices = [
                    i for i, n in enumerate(state["upload_order"]) if n in ("SHA256SUMS", "ABI-SDK-SHA256SUMS")
                ]
                payload_indices = [
                    i for i in range(len(state["upload_order"])) if i not in sig_indices and i not in checksum_indices
                ]
                self.assertEqual(len(sig_indices), 7)
                self.assertEqual(len(payload_indices), 12)
                self.assertEqual(len(checksum_indices), 2)
                self.assertLess(
                    max(sig_indices),
                    min(payload_indices),
                    f"Phase 1 (7 .sigstore.json) must finish before Phase 2 (12 payloads): {state['upload_order']}",
                )
                self.assertLess(
                    max(payload_indices),
                    min(checksum_indices),
                    f"Phase 2 (12 payloads) must finish before Phase 3 (SHA256SUMS): {state['upload_order']}",
                )
                patch_calls = [m for m in state["mutations"] if m[0] == "PATCH"]
                self.assertEqual(len(patch_calls), 1, f"only draft->public PATCH succeeded before 503: {patch_calls}")
                self.assertFalse(patch_calls[0][2]["draft"])
                self.assertFalse(patch_calls[0][2]["prerelease"])
                self.assertEqual(patch_calls[0][2]["make_latest"], "false")
                pub_064 = next(r for r in state["releases"] if r["tag_name"] == "v0.64.0")
                self.assertFalse(any(m[0] == "DELETE_ASSET" for m in state["mutations"]))

                # Retry check-existing while HTTP 503 persists -> MUST exit non-zero and NOT write noop marker!
                res = run_cmd(tmp_path, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "check-existing must exit non-zero when promote hits 503")
                self.assertFalse(noop_marker.exists(), "noop marker must NOT be written when promote fails")

                # Clear transient 503: check-existing retry sees HEALTHY v0.64.0, promotes it to latest, writes marker!
                state["fail_promote_status"] = None
                state["mutations"].clear()
                res = run_cmd(tmp_path, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(noop_marker.exists(), "check-existing must write noop marker after completing promotion")
                self.assertEqual(state["latest_release_id"], pub_064["id"], "check-existing retry must promote v0.64.0 to latest")
                self.assertEqual(
                    state["mutations"],
                    [("PATCH", f"/repos/{repo}/releases/{pub_064['id']}", {"make_latest": "true"})],
                )

                # Also verify `publish` directly on an already-published HEALTHY v0.64.0 whose latest is stale promotes it!
                state["latest_release_id"] = 10
                state["mutations"].clear()
                res = run_cmd(tmp_path, version="0.64.0", subcmd_args=["publish"], ca_pem=ca_064)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(state["latest_release_id"], pub_064["id"])
                self.assertEqual(
                    state["mutations"],
                    [("PATCH", f"/repos/{repo}/releases/{pub_064['id']}", {"make_latest": "true"})],
                )

                # 3. Finding 2 & 4 PoC: Healthy public release NO-OP even when a later rebuild has a DIFFERENT .tar.xz digest!
                rebuild_dir = tmp_path / "v064_rebuild"
                rebuild_dir.mkdir()
                (rebuild_dir / "RELEASE_NOTES.md").write_text("# 0.64.0\n\nNotes.\n", encoding="utf-8")
                seed_dist(rebuild_dir / "dist", "0.64.0", salt="different-rebuild-tar")
                state["mutations"].clear()
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(noop_marker.exists(), "healthy existing public release must no-op even if local rebuild differs")
                self.assertEqual(state["mutations"], [])
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["publish"], ca_pem=ca_064)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(state["mutations"], [], "publish must also no-op with 0 mutations on healthy public release")

                # 4a. Round-3 Finding 1 PoC: Transient HTTP 503 during asset download on existing public release
                #     MUST FAIL CLOSED (exit != 0) with ZERO DELETE/POST/PATCH mutations!
                noop_marker.unlink()
                state["fail_asset_download_status"] = 503
                state["mutations"].clear()
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "HTTP 503 during check-existing must fail closed")
                self.assertFalse(noop_marker.exists())
                self.assertEqual(state["mutations"], [])
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["publish"], ca_pem=ca_064)
                state["fail_asset_download_status"] = None
                self.assertNotEqual(res.returncode, 0, "HTTP 503 during publish must fail closed")
                self.assertEqual(state["mutations"], [], "HTTP 503 on public release must perform 0 DELETE/POST/PATCH mutations")

                # 4b. Round-3 Finding 2 PoC: Reissued tag on commit B while existing public release was signed for commit A
                #     (.1.13 mismatch) MUST FAIL CLOSED with ZERO mutations!
                commit_b = "b" * 40
                register_tag("0.64.0", sha_val=commit_b)
                state["mutations"].clear()
                res = run_cmd(
                    rebuild_dir,
                    version="0.64.0",
                    subcmd_args=["check-existing", "--marker", str(noop_marker)],
                    ca_pem=ca_064,
                    sha_override=commit_b,
                )
                self.assertNotEqual(res.returncode, 0, "reissued tag with .1.13 commit mismatch must fail check-existing closed")
                self.assertIn(".1.13", res.stderr)
                res = run_cmd(
                    rebuild_dir,
                    version="0.64.0",
                    subcmd_args=["publish"],
                    ca_pem=ca_064,
                    sha_override=commit_b,
                )
                self.assertNotEqual(res.returncode, 0, "reissued tag with .1.13 commit mismatch must fail publish closed")
                self.assertEqual(state["mutations"], [], "reissued tag mismatch must perform 0 mutations on public release")
                register_tag("0.64.0", annotated=True)

                # 4c. Round-3 Finding 1 PoC: Corrupt/tampered asset on an already-public release MUST FAIL CLOSED
                #     (exit != 0) with ZERO DELETE/POST/PATCH mutations (never delete live public signatures!).
                pub_rel = next(r for r in state["releases"] if r["tag_name"] == "v0.64.0")
                sums_asset = next(a for a in pub_rel["assets"] if a["name"] == "SHA256SUMS")
                orig_sums = state["asset_bytes"][sums_asset["id"]]
                tampered_sums = orig_sums + b"\n"
                state["asset_bytes"][sums_asset["id"]] = tampered_sums
                sums_asset["size"] = len(tampered_sums)
                sums_asset["digest"] = f"sha256:{hashlib.sha256(tampered_sums).hexdigest()}"

                state["mutations"].clear()
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "corrupt public release must fail check-existing closed")
                self.assertFalse(noop_marker.exists())
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["publish"], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "corrupt public release must fail publish closed")
                self.assertEqual(
                    state["mutations"],
                    [],
                    f"already-public release must NEVER have assets deleted/mutated: {state['mutations']}",
                )
                # Restore healthy v0.64.0 bytes for subsequent checks.
                state["asset_bytes"][sums_asset["id"]] = orig_sums
                sums_asset["size"] = len(orig_sums)
                sums_asset["digest"] = f"sha256:{hashlib.sha256(orig_sums).hexdigest()}"

                # 4d. Round-4 Finding 5 PoC: Transposed Darwin/Linux standalone abi-manifest-<target>.json
                #     on a published release (even with matching ABI-SDK-SHA256SUMS and asset digests!)
                #     MUST be deterministically caught and rejected by check-existing (classify_existing_release)!
                darwin_m = next(a for a in pub_rel["assets"] if a["name"] == "abi-manifest-aarch64-apple-darwin.json")
                linux_m = next(a for a in pub_rel["assets"] if a["name"] == "abi-manifest-x86_64-unknown-linux-gnu.json")
                abi_sums_asset = next(a for a in pub_rel["assets"] if a["name"] == "ABI-SDK-SHA256SUMS")
                orig_darwin_m = state["asset_bytes"][darwin_m["id"]]
                orig_linux_m = state["asset_bytes"][linux_m["id"]]
                orig_abi_sums = state["asset_bytes"][abi_sums_asset["id"]]
                state["asset_bytes"][darwin_m["id"]] = orig_linux_m
                state["asset_bytes"][linux_m["id"]] = orig_darwin_m
                darwin_m["size"] = len(orig_linux_m)
                darwin_m["digest"] = f"sha256:{hashlib.sha256(orig_linux_m).hexdigest()}"
                linux_m["size"] = len(orig_darwin_m)
                linux_m["digest"] = f"sha256:{hashlib.sha256(orig_darwin_m).hexdigest()}"
                rebuilt_abi_lines = []
                for line in orig_abi_sums.decode("utf-8").splitlines():
                    if line.endswith("  ./abi-manifest-aarch64-apple-darwin.json"):
                        rebuilt_abi_lines.append(
                            f"{hashlib.sha256(orig_linux_m).hexdigest()}  ./abi-manifest-aarch64-apple-darwin.json"
                        )
                    elif line.endswith("  ./abi-manifest-x86_64-unknown-linux-gnu.json"):
                        rebuilt_abi_lines.append(
                            f"{hashlib.sha256(orig_darwin_m).hexdigest()}  ./abi-manifest-x86_64-unknown-linux-gnu.json"
                        )
                    else:
                        rebuilt_abi_lines.append(line)
                swapped_abi_sums = ("\n".join(rebuilt_abi_lines) + "\n").encode("utf-8")
                state["asset_bytes"][abi_sums_asset["id"]] = swapped_abi_sums
                abi_sums_asset["size"] = len(swapped_abi_sums)
                abi_sums_asset["digest"] = f"sha256:{hashlib.sha256(swapped_abi_sums).hexdigest()}"
                state["mutations"].clear()
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "transposed Darwin/Linux standalone manifests must fail check-existing")
                self.assertIn("target", res.stderr)
                self.assertEqual(state["mutations"], [])
                # Restore healthy standalone manifests and ABI-SDK-SHA256SUMS.
                state["asset_bytes"][darwin_m["id"]] = orig_darwin_m
                state["asset_bytes"][linux_m["id"]] = orig_linux_m
                darwin_m["size"] = len(orig_darwin_m)
                darwin_m["digest"] = f"sha256:{hashlib.sha256(orig_darwin_m).hexdigest()}"
                linux_m["size"] = len(orig_linux_m)
                linux_m["digest"] = f"sha256:{hashlib.sha256(orig_linux_m).hexdigest()}"
                state["asset_bytes"][abi_sums_asset["id"]] = orig_abi_sums
                abi_sums_asset["size"] = len(orig_abi_sums)
                abi_sums_asset["digest"] = f"sha256:{hashlib.sha256(orig_abi_sums).hexdigest()}"

                # 4e. Round-5 Finding 5 PoC: Tampered `interface_table` on a published release
                #     (even with matching ABI-SDK-SHA256SUMS and valid target/interfaces/revisions!)
                #     MUST be caught via signed SDK `lifecycle.json` reconstruction!
                tampered_obj = json.loads(orig_darwin_m.decode("utf-8"))
                tampered_obj["interface_table"] = []
                tampered_darwin_m = (json.dumps(tampered_obj, indent=2) + "\n").encode("utf-8")
                state["asset_bytes"][darwin_m["id"]] = tampered_darwin_m
                darwin_m["size"] = len(tampered_darwin_m)
                darwin_m["digest"] = f"sha256:{hashlib.sha256(tampered_darwin_m).hexdigest()}"
                rebuilt_abi_lines = [
                    f"{hashlib.sha256(tampered_darwin_m).hexdigest()}  ./abi-manifest-aarch64-apple-darwin.json"
                    if line.endswith("  ./abi-manifest-aarch64-apple-darwin.json")
                    else line
                    for line in orig_abi_sums.decode("utf-8").splitlines()
                ]
                tampered_abi_sums = ("\n".join(rebuilt_abi_lines) + "\n").encode("utf-8")
                state["asset_bytes"][abi_sums_asset["id"]] = tampered_abi_sums
                abi_sums_asset["size"] = len(tampered_abi_sums)
                abi_sums_asset["digest"] = f"sha256:{hashlib.sha256(tampered_abi_sums).hexdigest()}"
                state["mutations"].clear()
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "tampered interface_table must fail check-existing")
                self.assertIn("interface_table", res.stderr)
                self.assertEqual(state["mutations"], [])
                # Restore healthy darwin manifest and ABI-SDK-SHA256SUMS.
                state["asset_bytes"][darwin_m["id"]] = orig_darwin_m
                darwin_m["size"] = len(orig_darwin_m)
                darwin_m["digest"] = f"sha256:{hashlib.sha256(orig_darwin_m).hexdigest()}"
                state["asset_bytes"][abi_sums_asset["id"]] = orig_abi_sums
                abi_sums_asset["size"] = len(orig_abi_sums)
                abi_sums_asset["digest"] = f"sha256:{hashlib.sha256(orig_abi_sums).hexdigest()}"

                # 5. Finding 6 PoC 1: Retracted tag (404) before POST /releases fails closed with 0 POST calls!
                retract_dir = tmp_path / "v069"
                retract_dir.mkdir()
                (retract_dir / "RELEASE_NOTES.md").write_text("# 0.69.0\n\nNotes.\n", encoding="utf-8")
                ca_069 = seed_dist(retract_dir / "dist", "0.69.0")
                # Do NOT register v0.69.0 in state["tags"] -> 404!
                state["mutations"].clear()
                res = run_cmd(retract_dir, version="0.69.0", subcmd_args=["publish"], ca_pem=ca_069)
                self.assertNotEqual(res.returncode, 0, "retracted tag before POST must fail closed")
                self.assertEqual(state["mutations"], [], "retracted tag must not create draft or recreate tag")

                # 6. Finding 6 PoC 2 + Round-4 Finding 2: Tag moved AFTER draft creation/upload and BEFORE PATCH
                #    fails closed with ZERO PATCH and ZERO DELETE mutations (never deletes a release before a
                #    confirmed public release occupies `(repo, tag_name)`), leaving draft unpublished.
                moved_dir = tmp_path / "v070"
                moved_dir.mkdir()
                (moved_dir / "RELEASE_NOTES.md").write_text("# 0.70.0\n\nNotes.\n", encoding="utf-8")
                ca_070 = seed_dist(moved_dir / "dist", "0.70.0")
                register_tag("0.70.0", sha_val=commit_sha)
                state["mutations"].clear()

                def move_tag_on_verify(_rid: int) -> None:
                    state["tags"]["v0.70.0"] = {
                        "ref": "refs/tags/v0.70.0",
                        "object": {"type": "commit", "sha": "9" * 40},
                    }

                state["on_get_release_id"] = move_tag_on_verify
                res = run_cmd(moved_dir, version="0.70.0", subcmd_args=["publish"], ca_pem=ca_070)
                state["on_get_release_id"] = None
                self.assertNotEqual(res.returncode, 0, "moved tag before PATCH must fail closed")
                self.assertFalse(any(m[0] == "PATCH" for m in state["mutations"]), "must never PATCH after tag moved")
                self.assertFalse(
                    any(m[0] in ("DELETE_RELEASE", "DELETE_ASSET") for m in state["mutations"]),
                    f"must never DELETE before a public release occupies tag: {state['mutations']}",
                )
                moved_rel = next(r for r in state["releases"] if r["tag_name"] == "v0.70.0")
                self.assertTrue(moved_rel["draft"], "aborted release must remain an unpublished draft")
                state["releases"] = [r for r in state["releases"] if r["tag_name"] != "v0.70.0"]

                # 7. Finding 6 PoC 3: Retracted tag on existing public release fails check-existing closed!
                del state["tags"]["v0.64.0"]
                res = run_cmd(rebuild_dir, version="0.64.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_064)
                self.assertNotEqual(res.returncode, 0, "retracted tag must fail check-existing closed")
                register_tag("0.64.0", annotated=True)

                # 8A. Round-4/5 Finding 2 PoC: Interleaved v0.75.0 appearing BETWEEN v0.71.0's list_all_releases()
                #     and pre-PATCH GET /releases/latest MUST NOT cause v0.71.0 to move `latest` backward!
                race_dir = tmp_path / "v071"
                race_dir.mkdir()
                (race_dir / "RELEASE_NOTES.md").write_text("# 0.71.0\n\nNotes.\n", encoding="utf-8")
                ca_071 = seed_dist(race_dir / "dist", "0.71.0")
                register_tag("0.71.0")
                state["mutations"].clear()
                list_calls = {"n": 0}

                def inject_v075_after_list_releases(_page: int) -> None:
                    list_calls["n"] += 1
                    # Call #1 is promote_latest_release's list_all_releases() (no sibling cleanup exists!).
                    if list_calls["n"] == 1 and not any(r["tag_name"] == "v0.75.0" for r in state["releases"]):
                        state["releases"].insert(
                            0,
                            {"id": 9999, "tag_name": "v0.75.0", "draft": False, "prerelease": False, "assets": []},
                        )
                        state["latest_release_id"] = 9999

                state["on_after_list_releases"] = inject_v075_after_list_releases
                res = run_cmd(race_dir, version="0.71.0", subcmd_args=["publish"], ca_pem=ca_071)
                state["on_after_list_releases"] = None
                self.assertEqual(res.returncode, 0, res.stderr)
                patch_calls = [m for m in state["mutations"] if m[0] == "PATCH"]
                self.assertEqual(
                    len(patch_calls),
                    1,
                    f"v0.71.0 must abort make_latest=true when v0.75.0 becomes latest before promotion: {patch_calls}",
                )
                self.assertEqual(patch_calls[0][2]["make_latest"], "false")
                self.assertEqual(state["latest_release_id"], 9999, "v0.71.0 must never overwrite latest backward from v0.75.0")

                # 8B. Round-5 Finding 2 PoC: Incomplete/empty v0.75.0 (`assets: []`) prevents v0.72.0 from
                #     promoting itself AND is NEVER patched by v0.72.0!
                state["releases"] = [r for r in state["releases"] if r["tag_name"] not in ("v0.71.0", "v0.75.0")]
                state["releases"].insert(
                    0,
                    {"id": 9998, "tag_name": "v0.75.0", "draft": False, "prerelease": False, "assets": []},
                )
                state["latest_release_id"] = pub_064["id"]  # v0.64.0 is currently latest; empty v0.75.0 is NOT latest.
                race2_dir = tmp_path / "v072"
                race2_dir.mkdir()
                (race2_dir / "RELEASE_NOTES.md").write_text("# 0.72.0\n\nNotes.\n", encoding="utf-8")
                ca_072 = seed_dist(race2_dir / "dist", "0.72.0")
                register_tag("0.72.0")
                state["mutations"].clear()
                res = run_cmd(race2_dir, version="0.72.0", subcmd_args=["publish"], ca_pem=ca_072)
                self.assertEqual(res.returncode, 0, res.stderr)
                patch_calls = [m for m in state["mutations"] if m[0] == "PATCH"]
                self.assertEqual(len(patch_calls), 1, f"must neither promote v0.72.0 nor promote empty v0.75.0: {patch_calls}")
                self.assertEqual(patch_calls[0][2]["make_latest"], "false")
                self.assertEqual(state["latest_release_id"], pub_064["id"], "broken empty v0.75.0 must NEVER be promoted to latest")

                # 8C. Round-6 Finding 5 PoC (a): Out-of-band BROKEN/EMPTY `v0.75.0` appearing DURING
                #     `v0.73.0`'s promotion PATCH MUST FAIL CLOSED (exit 1) with ZERO PATCH to `v0.75.0`!
                state["releases"] = [r for r in state["releases"] if r["tag_name"] not in ("v0.72.0", "v0.75.0")]
                state["latest_release_id"] = pub_064["id"]
                race3_dir = tmp_path / "v073"
                race3_dir.mkdir()
                (race3_dir / "RELEASE_NOTES.md").write_text("# 0.73.0\n\nNotes.\n", encoding="utf-8")
                ca_073 = seed_dist(race3_dir / "dist", "0.73.0")
                register_tag("0.73.0")
                state["mutations"].clear()

                def inject_broken_v075_on_promote(_rid: int, req: dict[str, Any]) -> None:
                    if req == {"make_latest": "true"} and not any(r["tag_name"] == "v0.75.0" for r in state["releases"]):
                        state["releases"].insert(
                            0,
                            {"id": 9997, "tag_name": "v0.75.0", "draft": False, "prerelease": False, "assets": []},
                        )

                state["on_before_patch"] = inject_broken_v075_on_promote
                res = run_cmd(race3_dir, version="0.73.0", subcmd_args=["publish"], ca_pem=ca_073)
                state["on_before_patch"] = None
                self.assertNotEqual(res.returncode, 0, "broken out-of-band v0.75.0 during promotion PATCH must fail closed")
                self.assertIn("v0.75.0", res.stderr)
                pub_073 = next(r for r in state["releases"] if r["tag_name"] == "v0.73.0")
                patch_targets = {m[1] for m in state["mutations"] if m[0] == "PATCH"}
                self.assertEqual(
                    patch_targets,
                    {f"/repos/{repo}/releases/{pub_073['id']}"},
                    f"must NEVER issue recovery PATCH to unhealthy v0.75.0: {state['mutations']}",
                )
                state["releases"] = [r for r in state["releases"] if r["tag_name"] not in ("v0.73.0", "v0.75.0")]
                state["latest_release_id"] = pub_064["id"]

                # 8C-2. Round-6 Finding 5 PoC (b): Out-of-band HEALTHY `v0.75.0` published DURING `v0.74.0`'s
                #       promotion PATCH is detected post-PATCH, cryptographically verified HEALTHY via live tag +
                #       `versions.toml` + `Cargo.toml` + `hya-bundle-sdk/Cargo.toml`, and restored to `latest`!
                v075_sha = "5" * 40
                v075_dir = tmp_path / "v075_oob"
                v075_dir.mkdir()
                (v075_dir / "RELEASE_NOTES.md").write_text("# 0.75.0\n\nNotes.\n", encoding="utf-8")
                # Use one shared CA bundle file (ca_074 + ca_075 concatenated) so verify_sigstore_bundle validates both.
                ca_075 = seed_dist(v075_dir / "dist", "0.75.0", sha_val=v075_sha)
                register_tag("0.75.0", sha_val=v075_sha)
                state["contents"][f"/repos/{repo}/contents/versions.toml?ref={v075_sha}"] = (
                    b'version = "0.75.0"\nabi_version = "3.0.0"\nminimum_backend_version = "0.60.0"\n'
                )
                state["contents"][f"/repos/{repo}/contents/Cargo.toml?ref={v075_sha}"] = (
                    b'[workspace.package]\nversion = "0.75.0"\n'
                )
                state["contents"][f"/repos/{repo}/contents/crates/hya-bundle-sdk/Cargo.toml?ref={v075_sha}"] = (
                    b'[package]\nname = "hya-bundle-sdk"\nversion = "0.1.0"\n'
                )
                res = run_cmd(v075_dir, version="0.75.0", subcmd_args=["publish"], ca_pem=ca_075, sha_override=v075_sha)
                self.assertEqual(res.returncode, 0, res.stderr)
                healthy_v075 = next(r for r in state["releases"] if r["tag_name"] == "v0.75.0")
                # Remove v0.75.0 temporarily, then inject it right as v0.74.0 sends PATCH make_latest=true!
                state["releases"] = [r for r in state["releases"] if r["id"] != healthy_v075["id"]]
                state["latest_release_id"] = pub_064["id"]

                v074_dir = tmp_path / "v074_oob"
                v074_dir.mkdir()
                (v074_dir / "RELEASE_NOTES.md").write_text("# 0.74.0\n\nNotes.\n", encoding="utf-8")
                ca_074 = seed_dist(v074_dir / "dist", "0.74.0")
                combined_ca = tmp_path / "combined_ca_074_075.pem"
                combined_ca.write_bytes(ca_074.read_bytes() + b"\n" + ca_075.read_bytes())
                register_tag("0.74.0")
                state["mutations"].clear()

                def inject_healthy_v075_on_promote(_rid: int, req: dict[str, Any]) -> None:
                    if req == {"make_latest": "true"} and not any(r["id"] == healthy_v075["id"] for r in state["releases"]):
                        state["releases"].insert(0, healthy_v075)
                        state["latest_release_id"] = healthy_v075["id"]

                state["on_before_patch"] = inject_healthy_v075_on_promote
                res = run_cmd(v074_dir, version="0.74.0", subcmd_args=["publish"], ca_pem=combined_ca)
                state["on_before_patch"] = None
                self.assertEqual(res.returncode, 0, f"healthy out-of-band v0.75.0 recovery must succeed: {res.stderr}")
                self.assertEqual(
                    state["latest_release_id"],
                    healthy_v075["id"],
                    "post-PATCH recovery must restore latest to healthy out-of-band v0.75.0",
                )
                recovery_patches = [
                    m for m in state["mutations"]
                    if m[0] == "PATCH" and m[1] == f"/repos/{repo}/releases/{healthy_v075['id']}" and m[2] == {"make_latest": "true"}
                ]
                self.assertEqual(len(recovery_patches), 1, f"expected single recovery PATCH for v0.75.0: {state['mutations']}")
                state["releases"] = [r for r in state["releases"] if r["tag_name"] not in ("v0.74.0", "v0.75.0")]
                state["latest_release_id"] = pub_064["id"]

                # 8D. Round-6 Finding 4 PoC:
                #     (a) Fresh staging drafts use `[CI staging — do not publish] <tag>`, reset to `<tag>` on final PATCH.
                #     (b) External publish mid-upload at Phase 1 (after 7 sigs), Phase 2 (after 19 assets), or Phase 3
                #         NEVER strands the release at 7 or 19 assets: finishes uploading all 21 assets additively
                #         (0 DELETEs!), restores clean title `<tag>`, verifies HEALTHY, and promotes `latest`!
                for barrier_phase, ver in ((1, "0.76.0"), (2, "0.77.0"), (3, "0.78.0")):
                    b_dir = tmp_path / f"barrier_{barrier_phase}"
                    b_dir.mkdir()
                    (b_dir / "RELEASE_NOTES.md").write_text(f"# {ver}\n\nNotes.\n", encoding="utf-8")
                    ca_b = seed_dist(b_dir / "dist", ver)
                    register_tag(ver)
                    state["mutations"].clear()
                    state["upload_order"].clear()
                    barrier_hits = {"n": 0}

                    def flip_draft_at_barrier(rid: int, target_hit: int = barrier_phase) -> None:
                        barrier_hits["n"] += 1
                        if barrier_hits["n"] == target_hit:
                            rel_obj = next((r for r in state["releases"] if r["id"] == rid), None)
                            if rel_obj is not None:
                                rel_obj["draft"] = False

                    state["on_get_release_id"] = flip_draft_at_barrier
                    res = run_cmd(b_dir, version=ver, subcmd_args=["publish"], ca_pem=ca_b)
                    state["on_get_release_id"] = None
                    self.assertEqual(
                        res.returncode,
                        0,
                        f"Phase {barrier_phase} external publish must complete all 21 assets additively: {res.stderr}",
                    )
                    post_call = next(m for m in state["mutations"] if m[0] == "POST")
                    self.assertEqual(post_call[2]["name"], f"[CI staging — do not publish] v{ver}")
                    self.assertEqual(len(state["upload_order"]), 21)
                    self.assertFalse(any(m[0] in ("DELETE_ASSET", "DELETE_RELEASE") for m in state["mutations"]))
                    pub_b = next(r for r in state["releases"] if r["tag_name"] == f"v{ver}")
                    self.assertEqual(pub_b["name"], f"v{ver}", "final metadata PATCH must clear staging title")
                    self.assertEqual(len(pub_b["assets"]), 21)
                    self.assertEqual(state["latest_release_id"], pub_b["id"])
                    state["releases"] = [r for r in state["releases"] if r["tag_name"] != f"v{ver}"]
                    state["latest_release_id"] = pub_064["id"]

                # 8D-2. Round-6 Finding 4 PoC (retry on interrupted 19-asset public release):
                #       An existing public release with 19 verified assets (7 sigs + 12 payloads, missing
                #       ABI-SDK-SHA256SUMS + SHA256SUMS) is classified INCOMPLETE_ADDITIVE by `check-existing`,
                #       then additively completed by `publish` (uploading ONLY the 2 missing files, 0 DELETEs,
                #       even with newly signed local ephemeral .sigstore.json bundles!), verified HEALTHY, and promoted!
                add_dir = tmp_path / "v079_additive"
                add_dir.mkdir()
                (add_dir / "RELEASE_NOTES.md").write_text("# 0.79.0\n\nNotes.\n", encoding="utf-8")
                ca_079 = seed_dist(add_dir / "dist", "0.79.0")
                register_tag("0.79.0")
                res = run_cmd(add_dir, version="0.79.0", subcmd_args=["publish"], ca_pem=ca_079)
                self.assertEqual(res.returncode, 0, res.stderr)
                pub_079 = next(r for r in state["releases"] if r["tag_name"] == "v0.79.0")
                # Simulate interrupted upload: drop ABI-SDK-SHA256SUMS and SHA256SUMS, set staging title, stale latest.
                pub_079["assets"] = [a for a in pub_079["assets"] if a["name"] not in ("SHA256SUMS", "ABI-SDK-SHA256SUMS")]
                pub_079["name"] = "[CI staging — do not publish] v0.79.0"
                self.assertEqual(len(pub_079["assets"]), 19)
                state["latest_release_id"] = pub_064["id"]

                # Re-sign local dist/ with fresh ephemeral key (same payloads/manifests, NEW .sigstore.json bytes)
                # to prove retry verifies existing public .sigstore.json against dist/ instead of byte-comparing!
                retry_079_dir = tmp_path / "v079_retry"
                retry_079_dir.mkdir()
                (retry_079_dir / "RELEASE_NOTES.md").write_text("# 0.79.0\n\nNotes.\n", encoding="utf-8")
                shutil.copytree(add_dir / "dist", retry_079_dir / "dist")
                _, fresh_key, fresh_der = self._create_synthetic_fulcio_ca(retry_079_dir, tag="v0.79.0", commit_sha=commit_sha, suffix="retry")
                for sf in (retry_079_dir / "dist").glob("*.sigstore.json"):
                    target_blob = (retry_079_dir / "dist" / sf.name[: -len(".sigstore.json")]).read_bytes()
                    sf.write_bytes(self._sign_synthetic_bundle(fresh_key, fresh_der, target_blob))

                if noop_marker.exists():
                    noop_marker.unlink()
                state["mutations"].clear()
                res = run_cmd(retry_079_dir, version="0.79.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_079)
                self.assertEqual(res.returncode, 0, f"check-existing must classify 19-asset partial release INCOMPLETE_ADDITIVE: {res.stderr}")
                self.assertFalse(noop_marker.exists(), "INCOMPLETE_ADDITIVE must NOT write noop marker")
                self.assertEqual(state["mutations"], [])

                state["upload_order"].clear()
                res = run_cmd(retry_079_dir, version="0.79.0", subcmd_args=["publish"], ca_pem=ca_079)
                self.assertEqual(res.returncode, 0, f"publish must additively upload ONLY the 2 missing checksum files: {res.stderr}")
                self.assertEqual(sorted(state["upload_order"]), ["ABI-SDK-SHA256SUMS", "SHA256SUMS"])
                self.assertFalse(any(m[0] in ("DELETE_ASSET", "DELETE_RELEASE", "POST") for m in state["mutations"]))
                self.assertEqual(len(pub_079["assets"]), 21)
                self.assertEqual(pub_079["name"], "v0.79.0")
                self.assertEqual(state["latest_release_id"], pub_079["id"])

                # 8D-3. Round-6 Finding 4 PoC (foreign asset OR corrupt payload on partial public release fails closed with 0 mutations!):
                pub_079["assets"] = [a for a in pub_079["assets"] if a["name"] != "SHA256SUMS"]
                # First test corrupt/mismatched payload digest on partial release:
                tar_asset = next(a for a in pub_079["assets"] if a["name"].endswith(".tar.xz"))
                orig_tar_digest = tar_asset["digest"]
                tar_asset["digest"] = "sha256:" + "f" * 64
                state["mutations"].clear()
                res = run_cmd(retry_079_dir, version="0.79.0", subcmd_args=["publish"], ca_pem=ca_079)
                self.assertNotEqual(res.returncode, 0, "mismatched payload digest on partial public release must fail closed")
                self.assertEqual(state["mutations"], [], "mismatched payload digest must perform 0 mutations")
                tar_asset["digest"] = orig_tar_digest

                # Next test foreign asset injected on partial release:
                pub_079["assets"].append({"id": 777777, "name": "evil.bin", "state": "uploaded", "size": 4, "digest": "sha256:" + "0" * 64})
                state["mutations"].clear()
                res = run_cmd(retry_079_dir, version="0.79.0", subcmd_args=["check-existing", "--marker", str(noop_marker)], ca_pem=ca_079)
                self.assertNotEqual(res.returncode, 0, "foreign asset on partial public release must fail check-existing closed")
                res = run_cmd(retry_079_dir, version="0.79.0", subcmd_args=["publish"], ca_pem=ca_079)
                self.assertNotEqual(res.returncode, 0, "foreign asset on partial public release must fail publish closed")
                self.assertEqual(state["mutations"], [], "foreign asset rejection must perform 0 mutations")
                state["releases"] = [r for r in state["releases"] if r["tag_name"] != "v0.79.0"]
                state["latest_release_id"] = pub_064["id"]

                # 9. Round-5 Finding 3 PoC: ZERO DELETE /releases/assets/<id> calls, fresh-draft staging,
                #    NEVER delete pre-existing maintainer/sibling drafts D1, and HTTP 422 race deletes ONLY my_draft_id!
                fail_dir = tmp_path / "v066"
                fail_dir.mkdir()
                (fail_dir / "RELEASE_NOTES.md").write_text("# 0.66.0\n\nNotes.\n", encoding="utf-8")
                ca_066 = seed_dist(fail_dir / "dist", "0.66.0")
                register_tag("0.66.0")
                # Pre-seed a maintainer's draft D1 with custom notes and attachment!
                maintainer_draft_id = 44444
                state["releases"].insert(
                    0,
                    {
                        "id": maintainer_draft_id,
                        "tag_name": "v0.66.0",
                        "name": "Maintainer curated notes",
                        "body": "Hand-written release notes",
                        "draft": True,
                        "prerelease": False,
                        "assets": [{"id": 99001, "name": "maintainer-notes.txt", "state": "uploaded", "size": 12}],
                    },
                )
                state["mutations"].clear()
                state["fail_upload_name"] = "SHA256SUMS.sigstore.json"
                res = run_cmd(fail_dir, version="0.66.0", subcmd_args=["publish"], ca_pem=ca_066)
                self.assertNotEqual(res.returncode, 0, "upload failure must fail fatally")
                self.assertFalse(any(m[0] == "PATCH" for m in state["mutations"]), "failed upload must never publish draft")
                self.assertFalse(
                    any(m[0] in ("DELETE_RELEASE", "DELETE_ASSET") for m in state["mutations"]),
                    f"upload failure before public release must call ZERO DELETEs: {state['mutations']}",
                )

                # Retry creates a FRESH draft D2, uploads all 21 assets without ANY DELETE_ASSET or DELETE_RELEASE,
                # publishes D2, and preserves maintainer draft D1 untouched!
                state["fail_upload_name"] = None
                state["mutations"].clear()
                state["upload_order"].clear()
                res = run_cmd(fail_dir, version="0.66.0", subcmd_args=["publish"], ca_pem=ca_066)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(any(m[0] == "POST" for m in state["mutations"]), "retry must create a fresh draft")
                self.assertFalse(
                    any(m[0] in ("DELETE_ASSET", "DELETE_RELEASE") for m in state["mutations"]),
                    f"normal publish must NEVER call DELETE on assets or sibling/maintainer drafts: {state['mutations']}",
                )
                self.assertEqual(len(state["upload_order"]), 21)
                pub_066 = next(r for r in state["releases"] if r["tag_name"] == "v0.66.0" and r["draft"] is False)
                self.assertNotEqual(pub_066["id"], maintainer_draft_id)
                preserved_d1 = next((r for r in state["releases"] if r["id"] == maintainer_draft_id), None)
                self.assertIsNotNone(preserved_d1, "maintainer draft D1 must NEVER be deleted")
                self.assertEqual(preserved_d1["body"], "Hand-written release notes")
                self.assertEqual(preserved_d1["assets"][0]["name"], "maintainer-notes.txt")

                # 9a. Round-5 Findings 1 & 3 PoC (HTTP 422 on PATCH draft: false):
                #     - Deletes ONLY `my_draft_id` (NEVER touches maintainer draft D1!), verifies HEALTHY raced_pub,
                #       AND promotes raced_pub to `latest` if stale!
                #     - If concurrent publisher published a BROKEN/EMPTY v0.66.2 -> deletes ONLY my_draft_id, exits 1!
                v0661_dir = tmp_path / "v0661"
                v0661_dir.mkdir()
                (v0661_dir / "RELEASE_NOTES.md").write_text("# 0.66.1\n\nNotes.\n", encoding="utf-8")
                ca_0661 = seed_dist(v0661_dir / "dist", "0.66.1")
                register_tag("0.66.1")
                res = run_cmd(v0661_dir, version="0.66.1", subcmd_args=["publish"], ca_pem=ca_0661)
                self.assertEqual(res.returncode, 0, res.stderr)
                healthy_0661 = next(r for r in state["releases"] if r["tag_name"] == "v0.66.1")
                state["releases"] = [r for r in state["releases"] if r["id"] != healthy_0661["id"]]
                state["latest_release_id"] = pub_066["id"]  # v0.66.0 is latest; v0.66.1 needs promotion!
                # Seed a maintainer draft for v0.66.1 to verify it survives the 422 race!
                d1_0661_id = 44445
                state["releases"].insert(
                    0,
                    {"id": d1_0661_id, "tag_name": "v0.66.1", "body": "Maintainer D1", "draft": True, "prerelease": False, "assets": []},
                )
                state["mutations"].clear()

                def inject_raced_healthy_0661(_rid: int, req: dict[str, Any]) -> None:
                    if req.get("draft") is False and not any(r["id"] == healthy_0661["id"] for r in state["releases"]):
                        state["releases"].insert(0, healthy_0661)

                state["on_before_patch"] = inject_raced_healthy_0661
                res = run_cmd(v0661_dir, version="0.66.1", subcmd_args=["publish"], ca_pem=ca_0661)
                state["on_before_patch"] = None
                self.assertEqual(res.returncode, 0, f"422 race against healthy public release must exit 0: {res.stderr}")
                del_rels = [m[2] for m in state["mutations"] if m[0] == "DELETE_RELEASE"]
                self.assertEqual(len(del_rels), 1, f"must delete ONLY my_draft_id: {del_rels}")
                self.assertNotIn(d1_0661_id, del_rels, "maintainer draft D1 must survive HTTP 422 race")
                self.assertTrue(any(r["id"] == d1_0661_id for r in state["releases"]))
                self.assertFalse(any(m[0] == "DELETE_ASSET" for m in state["mutations"]))
                self.assertEqual(state["latest_release_id"], healthy_0661["id"], "422 HEALTHY path must promote latest")

                # Now 422 race against a BROKEN/EMPTY public v0.66.2 -> deletes ONLY my_draft_id, exits 1, NEVER mutates public!
                v0662_dir = tmp_path / "v0662"
                v0662_dir.mkdir()
                (v0662_dir / "RELEASE_NOTES.md").write_text("# 0.66.2\n\nNotes.\n", encoding="utf-8")
                ca_0662 = seed_dist(v0662_dir / "dist", "0.66.2")
                register_tag("0.66.2")
                state["mutations"].clear()

                def inject_raced_broken_0662(_rid: int, req: dict[str, Any]) -> None:
                    if req.get("draft") is False and not any(r["id"] == 88888 for r in state["releases"]):
                        state["releases"].insert(
                            0,
                            {"id": 88888, "tag_name": "v0.66.2", "draft": False, "prerelease": False, "assets": []},
                        )

                state["on_before_patch"] = inject_raced_broken_0662
                res = run_cmd(v0662_dir, version="0.66.2", subcmd_args=["publish"], ca_pem=ca_0662)
                state["on_before_patch"] = None
                self.assertNotEqual(res.returncode, 0, "422 race against broken public release must fail closed")
                self.assertFalse(any(m[0] == "DELETE_ASSET" for m in state["mutations"]))
                self.assertTrue(any(r["id"] == 88888 and r["draft"] is False for r in state["releases"]))
                self.assertEqual(len([r for r in state["releases"] if r["tag_name"] == "v0.66.2"]), 1)

                # 9b. Round-3 Finding 7 + Round-4 Finding 3 PoC: Full `/releases?per_page=100` pagination!
                #     v1.0.0 is currently `latest`, while v2.0.0 (stable, assets: []) sits behind 105 prereleases
                #     (past both 30 AND page 1 of per_page=100). Publishing v1.1.0 MUST paginate page 2, see v2.0.0,
                #     publish v1.1.0 with make_latest="false", NOT promote v1.1.0, AND NOT promote empty v2.0.0!
                state["releases"] = (
                    [
                        {"id": 6000 + i, "tag_name": f"v2.0.1-rc.{i}", "draft": False, "prerelease": True, "assets": []}
                        for i in range(105)
                    ]
                    + [
                        {"id": 7000, "tag_name": "v2.0.0", "draft": False, "prerelease": False, "assets": []},
                        {"id": 7001, "tag_name": "v1.0.0", "draft": False, "prerelease": False, "assets": []},
                    ]
                )
                state["latest_release_id"] = 7001
                v11_dir = tmp_path / "v110"
                v11_dir.mkdir()
                (v11_dir / "RELEASE_NOTES.md").write_text("# 1.1.0\n\nNotes.\n", encoding="utf-8")
                ca_110 = seed_dist(v11_dir / "dist", "1.1.0")
                register_tag("1.1.0")
                state["mutations"].clear()
                state["get_paths"].clear()
                res = run_cmd(v11_dir, version="1.1.0", subcmd_args=["publish"], ca_pem=ca_110)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn(f"/repos/{repo}/releases?per_page=100&page=2", state["get_paths"])
                v11_patches = [m for m in state["mutations"] if m[0] == "PATCH"]
                self.assertEqual(len(v11_patches), 1, f"must not promote v1.1.0 or empty v2.0.0: {v11_patches}")
                self.assertEqual(
                    v11_patches[0][2]["make_latest"],
                    "false",
                    "v2.0.0 behind >100 prereleases must prevent v1.1.0 from setting make_latest=true",
                )
                self.assertEqual(
                    state["latest_release_id"],
                    7001,
                    "empty v2.0.0 must NOT be promoted; latest must remain v1.0.0",
                )

                # 10. Prerelease sets prerelease=True and make_latest="false", and O(1) rerun finds it regardless of page depth!
                pre_dir = tmp_path / "v068rc1"
                pre_dir.mkdir()
                (pre_dir / "RELEASE_NOTES.md").write_text("# 0.68.0-rc.1\n\nRC.\n", encoding="utf-8")
                ca_pre = seed_dist(pre_dir / "dist", "0.68.0-rc.1")
                register_tag("0.68.0-rc.1")
                state["mutations"].clear()
                res = run_cmd(pre_dir, version="0.68.0-rc.1", subcmd_args=["publish"], ca_pem=ca_pre)
                self.assertEqual(res.returncode, 0, res.stderr)
                patch_call = next(m for m in state["mutations"] if m[0] == "PATCH")
                self.assertTrue(patch_call[2]["prerelease"])
                self.assertEqual(patch_call[2]["make_latest"], "false")

                # 11. If PATCH unexpectedly returns draft=True, publisher MUST fail fatally!
                bad_patch_dir = tmp_path / "v067"
                bad_patch_dir.mkdir()
                (bad_patch_dir / "RELEASE_NOTES.md").write_text("# 0.67.0\n\nNotes.\n", encoding="utf-8")
                ca_067 = seed_dist(bad_patch_dir / "dist", "0.67.0")
                register_tag("0.67.0")
                state["force_patch_draft"] = True
                res = run_cmd(bad_patch_dir, version="0.67.0", subcmd_args=["publish"], ca_pem=ca_067)
                state["force_patch_draft"] = None
                self.assertNotEqual(res.returncode, 0, "PATCH response with draft=true must fail fatally")
        finally:
            server.shutdown()
            server.server_close()

    def test_ci_bun_is_checksum_pinned_like_the_release_installer(self) -> None:
        for path in [*REPO.glob(".github/workflows/*.yml"), *REPO.glob(".github/actions/*/action.yml")]:
            self.assertNotIn("bun.sh/install", path.read_text(encoding="utf-8"), path)
        sha256 = re.compile(r"\b[0-9a-f]{64}\b")
        pinned = set(sha256.findall(repo_text(".github/actions/setup-bun/action.yml")))
        self.assertEqual(len(pinned), 4)
        self.assertLessEqual(pinned, set(sha256.findall(repo_text("scripts/hya-install.sh"))))

    def test_frontend_only_changes_run_the_xtask_guards_that_scan_packages(self) -> None:
        guards = "cargo test --locked -p xtask --bin xtask -- repo_rules boundary"
        frontend = job_block(repo_text(".github/workflows/ci.yml"), "frontend")
        self.assertIn(guards, frontend)
        spec = importlib.util.spec_from_file_location("check_changed", REPO / "scripts/check-changed.py")
        check_changed = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(check_changed)
        cmds = [cmd for _, cmd in check_changed.commands(["packages/hya-tui/src/app.tsx"])]
        self.assertTrue(any("repo_rules boundary" in cmd for cmd in cmds), cmds)

    def test_generated_code_drift_check_covers_relay(self) -> None:
        build = job_block(repo_text(".github/workflows/ci.yml"), "build-bin")
        drift = re.search(r'(?s)"\$\{RUNNER_TEMP\}/ci-bins/xtask" gen-api\n(.*?)git diff HEAD --exit-code', build)
        self.assertIsNotNone(drift)
        self.assertIn('"${RUNNER_TEMP}/ci-bins/xtask" gen-relay\n', drift.group(1))

    def test_workflow_cargo_packages_exist_in_the_workspace(self) -> None:
        workspace = tomllib.loads(repo_text("Cargo.toml"))["workspace"]
        manifests = [m for pattern in workspace["members"] for m in REPO.glob(f"{pattern}/Cargo.toml")]
        packages = {tomllib.loads(m.read_text(encoding="utf-8"))["package"]["name"] for m in manifests}
        for path in REPO.glob(".github/workflows/*.yml"):
            text = path.read_text(encoding="utf-8").replace("\\\n", " ")
            for line in text.splitlines():
                if "cargo " in line:
                    for package in re.findall(r"\s-p\s+([\w-]+)", line):
                        self.assertIn(package, packages, f"{path.name}: {line.strip()}")


if __name__ == "__main__":
    unittest.main()
