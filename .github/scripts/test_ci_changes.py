#!/usr/bin/env python3
"""Unit tests for `.github/scripts/ci_changes.py`."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import io
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import textwrap
import threading
import time
import tomllib
import unittest
import urllib.parse
import zipfile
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
            ".github/workflows/release.yml",
            ".github/actions/setup-rust/action.yml",
            "crates/xtask/src/package_abi_v3_sdk.rs",
            "Cargo.lock",
            "rust-toolchain.toml",
        ]:
            with self.subTest(abi_path=abi_path):
                self.assertTrue(classify_paths([abi_path]).abi_v3)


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
        validate = fast_release.split("- name: Validate release tag and metadata\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn("compare/$GITHUB_SHA...main", validate)
        self.assertIn("check_name=ci-gate", validate)

        # Fallback tag build and fallback publish are strictly gated on fast-release
        # succeeding (meaning tag/main/ci-gate/version checks passed) with published=false.
        build = job_block(release, "build")
        self.assertIn("needs: [fast-release, plan]\n", build)
        self.assertIn("needs.fast-release.result == 'success'", build)
        self.assertIn("needs.fast-release.outputs.published == 'false'", build)
        fallback = job_block(release, "fallback-release")
        self.assertIn("needs: [fast-release, build]\n", fallback)
        self.assertIn("needs.fast-release.result == 'success'", fallback)
        self.assertIn("needs.fast-release.outputs.published == 'false'", fallback)
        self.assertIn("needs.build.result == 'success'", fallback)

    def test_release_and_install_smoke_yaml_and_architecture(self) -> None:
        if yaml is None:
            self.skipTest("PyYAML not installed")
        release_text = repo_text(".github/workflows/release.yml")
        smoke_text = repo_text(".github/workflows/install-smoke.yml")
        release_doc = yaml.safe_load(release_text)
        smoke_doc = yaml.safe_load(smoke_text)

        # Triggers & concurrency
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
            "release-${{ github.event_name }}-${{ github.ref }}",
        )
        self.assertEqual(
            release_doc["concurrency"]["cancel-in-progress"],
            "${{ github.ref_type != 'tag' }}",
        )

        # Jobs & fast-release invariants (Fulcio OfficialPolicy + zero checkout + no gh release clobber)
        jobs = release_doc["jobs"]
        self.assertEqual(list(jobs.keys()), ["fast-release", "plan", "build", "fallback-release"])
        fast = jobs["fast-release"]
        self.assertEqual(fast["if"], "github.ref_type == 'tag'")
        self.assertEqual(fast["runs-on"], "ubuntu-22.04")
        self.assertEqual(fast["environment"], "release")
        self.assertNotIn("needs", fast)
        fast_uses = [step["uses"] for step in fast["steps"] if "uses" in step]
        self.assertEqual(fast_uses, ["sigstore/cosign-installer@881c63bd87e38389154debd8331404ce7ca8a3ab"])
        self.assertNotIn("actions/attest-build-provenance", release_text)
        self.assertNotIn("gh release ", release_text)

        # plan restricts pull_request to same-repo PRs targeting main and labelled `release`.
        plan = jobs["plan"]
        self.assertIn("github.event.pull_request.head.repo.full_name == github.repository", plan["if"])
        self.assertIn("github.event.pull_request.base.ref == 'main'", plan["if"])
        self.assertIn("contains(github.event.pull_request.labels.*.name, 'release')", plan["if"])
        self.assertEqual(set(plan["outputs"].keys()), {"mode", "version"})

        # build checks out pull_request.head.sha when triggered by pull_request,
        # exposes explicit Mode prebuild step, restores baseline ARM64 lld flags,
        # uploads build-provenance-*.json, and guards always() with !cancelled().
        build = jobs["build"]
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
        upload_step = next(s for s in build["steps"] if str(s.get("uses", "")).startswith("actions/upload-artifact@"))
        self.assertEqual(upload_step["with"]["retention-days"], 14)
        self.assertIn("dist/build-provenance-*.json", upload_step["with"]["path"])

        # fallback-release signs on GitHub-hosted ubuntu-22.04 directly in release.yml
        # and guards always() with !cancelled().
        fallback = jobs["fallback-release"]
        self.assertIn("!cancelled()", fallback["if"])
        self.assertEqual(fallback["runs-on"], "ubuntu-22.04")
        self.assertEqual(fallback["environment"], "release")
        self.assertEqual(
            fallback["permissions"],
            {"contents": "write", "checks": "read", "id-token": "write"},
        )

        # install-smoke pins macOS to macos-26.
        smoke_matrix = smoke_doc["jobs"]["install"]["strategy"]["matrix"]["include"]
        mac_entry = next(m for m in smoke_matrix if m["target"] == "aarch64-apple-darwin")
        self.assertEqual(mac_entry["runner"], "macos-26")

    def _extract_release_scripts(self) -> dict[str, list[str]]:
        release_text = repo_text(".github/workflows/release.yml")
        raw_blocks = [
            textwrap.dedent(m.group(1))
            for m in re.finditer(r"<<'PY'[^\n]*\n(.*?)\n[ \t]+PY\b", release_text, re.S)
        ]
        self.assertGreaterEqual(len(raw_blocks), 8)
        by_name: dict[str, list[str]] = {}
        for idx, src in enumerate(raw_blocks):
            with self.subTest(script_index=idx):
                # ubuntu-22.04 ships Python 3.10 (no tomllib in stdlib).
                self.assertNotIn("import tomllib", src)
                compile(src, f"release.yml#script-{idx}", "exec")
            first_line = src.splitlines()[0].strip()
            self.assertTrue(first_line.startswith("# release-script: "), f"script {idx} missing marker: {first_line!r}")
            name = first_line.split(": ", 1)[1].strip()
            by_name.setdefault(name, []).append(src)
        # fast-release and fallback-release must share the exact same publisher code.
        self.assertEqual(len(by_name["release-publisher"]), 2)
        self.assertEqual(by_name["release-publisher"][0], by_name["release-publisher"][1])
        return by_name

    @staticmethod
    def _build_target_zip(
        target: str,
        *,
        version: str = "0.64.0",
        abi_version: str = "3.0.0",
        sdk_version: str = "0.1.0",
        tree_sha: str = "b" * 40,
        wf_sha256: str = "",
        event_name: str = "push",
        pr_base_sha: str = "",
        include_provenance: bool = True,
        corrupt_archive_bytes: bool = False,
        extra_sha_line: str | None = None,
        override_kit_name: str | None = None,
        override_sdk_name: str | None = None,
    ) -> tuple[bytes, dict[str, bytes]]:
        archive_name = f"hya-{version}-{target}.tar.xz"
        kit_name = override_kit_name or f"hya-abi-v3-kit-{abi_version}-{target}.tar.gz"
        sdk_name = override_sdk_name or f"hya-abi-v3-sdk-{sdk_version}-{target}.tar.gz"
        manifest_name = f"abi-manifest-{target}.json"

        archive_bytes = f"archive-{version}-{target}".encode("utf-8")
        kit_bytes = f"kit-{abi_version}-{target}".encode("utf-8")
        sdk_bytes = f"sdk-{sdk_version}-{target}".encode("utf-8")
        manifest_bytes = json.dumps({"abi_major": 3, "target": target}).encode("utf-8") + b"\n"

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
                "event_name": event_name,
                "pr_base_sha": pr_base_sha,
            }
            files[f"build-provenance-{target}.json"] = (json.dumps(prov, indent=2, sort_keys=True) + "\n").encode("utf-8")

        buf = io.BytesIO()
        with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
            for fname, payload in files.items():
                zf.writestr(fname, payload)
        return buf.getvalue(), files

    def test_release_inline_python_scripts_compile_and_execute(self) -> None:
        scripts = self._extract_release_scripts()
        fast_validate_script = scripts["fast-validate"][0]
        donor_acquire_script = scripts["fast-donor-acquire"][0]
        plan_script = scripts["plan-classify"][0]
        build_prov_script = scripts["build-provenance"][0]
        fallback_prep_script = scripts["fallback-prepare-and-verify"][0]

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
            repo = "chrono-foundry/hya"
            wf_bytes = b"name: release\n# canonical v1\n"
            wf_sha256 = hashlib.sha256(wf_bytes).hexdigest()

            def seed_common(version: str = "0.64.0", ci_run_id: int = 4242) -> None:
                routes.clear()
                get_log.clear()
                set_json(f"/repos/{repo}/compare/{sha}...main?per_page=1", {"status": "identical"})
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&status=completed&per_page=100",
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
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100",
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
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (200, wf_bytes)
                set_json(f"/repos/{repo}/compare/{pr_base_sha}...main?per_page=1", {"status": "ahead"})

            def seed_donor_artifacts(run_id: int, **zip_kwargs: object) -> None:
                arts = []
                for t in targets:
                    zbytes, _ = self._build_target_zip(t, wf_sha256=wf_sha256, tree_sha=tree, **zip_kwargs)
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

                # --- Finding 9: canonical ci.yml + github-actions ci-gate binding ---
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
                val_args = [
                    sys.executable,
                    "-c",
                    fast_validate_script,
                    "0.64.0",
                    f"compare/{sha}...main?per_page=1",
                    f"actions/workflows/ci.yml/runs?head_sha={sha}&status=completed&per_page=100",
                    f"commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100",
                ]
                res = subprocess.run(val_args, cwd=tmp, env=val_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                env_txt = env_file.read_text(encoding="utf-8")
                self.assertIn("VERSION=0.64.0", env_txt)
                self.assertIn("ABI_VERSION=3.0.0", env_txt)
                self.assertIn("SDK_VERSION=0.1.0", env_txt)
                self.assertIn(f"TAG_TREE_SHA={tree}", env_txt)
                self.assertIn(f"TAG_WORKFLOW_SHA256={wf_sha256}", env_txt)

                # Finding 9 PoC 1: failed LATEST canonical ci.yml run + older green ci-gate MUST BE REJECTED.
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&status=completed&per_page=100",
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
                                "conclusion": "success",
                            },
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

                # Finding 9 PoC 2: spoofed non-github-actions ci-gate check-run MUST BE REJECTED.
                seed_common("0.64.0", ci_run_id=4242)
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100",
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

                # Finding 9 PoC 3: green github-actions ci-gate from a DIFFERENT workflow run ID MUST BE REJECTED.
                set_json(
                    f"/repos/{repo}/commits/{sha}/check-runs?check_name=ci-gate&status=completed&per_page=100",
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

                # Finding 9 PoC 4: pull_request-only ci.yml run MUST BE REJECTED (must be push or workflow_dispatch).
                seed_common("0.64.0", ci_run_id=4242)
                set_json(
                    f"/repos/{repo}/actions/workflows/ci.yml/runs?head_sha={sha}&status=completed&per_page=100",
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

                # --- Finding 1 PoC: build-provenance script generates exact provenance JSON ---
                git_repo = tmp_path / "git_repo"
                git_repo.mkdir()
                subprocess.run(["git", "init", "-b", "main"], cwd=git_repo, check=True, capture_output=True)
                subprocess.run(["git", "config", "user.email", "ci@example.com"], cwd=git_repo, check=True)
                subprocess.run(["git", "config", "user.name", "CI"], cwd=git_repo, check=True)
                (git_repo / ".github/workflows").mkdir(parents=True)
                (git_repo / ".github/workflows/release.yml").write_bytes(wf_bytes)
                subprocess.run(["git", "add", "."], cwd=git_repo, check=True)
                subprocess.run(["git", "commit", "-m", "chore: init"], cwd=git_repo, check=True, capture_output=True)
                expected_git_tree = subprocess.check_output(
                    ["git", "rev-parse", "HEAD^{tree}"], cwd=git_repo, text=True
                ).strip()
                prov_out = git_repo / "build-provenance-x86_64-unknown-linux-gnu.json"
                prov_res = subprocess.run(
                    [sys.executable, "-c", build_prov_script, str(prov_out), "x86_64-unknown-linux-gnu"],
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
                        "event_name": "pull_request",
                        "pr_base_sha": pr_base_sha,
                    },
                )

                # --- Finding 1 + Plan: PR donor with mismatched pr_base release.yml is REJECTED ---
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

                seed_common("0.64.0")
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (
                    200,
                    b"name: release\n# OLD PR BASE WORKFLOW\n",
                )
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
                            }
                        ]
                    },
                )
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&per_page=30", {"workflow_runs": []})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?per_page=100", {"workflow_runs": []})
                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=pr_base_sha)

                if donor_ready.exists():
                    donor_ready.unlink()
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "PR donor with mismatched pr_base release.yml must be rejected")

                # Finding 1 PoC 2: PR donor with empty pr_base_sha or missing build-provenance-$TARGET.json is REJECTED.
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (200, wf_bytes)
                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha="")
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "PR donor with empty pr_base_sha must be rejected")

                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=pr_base_sha, include_provenance=False)
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "donor missing build-provenance-$TARGET.json must be rejected")

                # Restore mismatched pr_base_sha release.yml to verify plan also rejects it.
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (
                    200,
                    b"name: release\n# OLD PR BASE WORKFLOW\n",
                )
                seed_donor_artifacts(501, event_name="pull_request", pr_base_sha=pr_base_sha)

                # plan must also classify mode=prebuild (NOT skip) when PR base release.yml mismatches!
                set_json(f"/repos/{repo}/git/ref/tags/v0.64.0", [{"ref": "refs/tags/v0.64.0-rc.1"}])
                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, "-c", plan_script], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=prebuild", out_file.read_text(encoding="utf-8"))

                # Now align pr_base_sha release.yml, but mark pr_base_sha as diverged from main -> MUST BE REJECTED!
                routes[f"/repos/{repo}/contents/.github/workflows/release.yml?ref={pr_base_sha}"] = (200, wf_bytes)
                set_json(f"/repos/{repo}/compare/{pr_base_sha}...main?per_page=1", {"status": "diverged"})
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "PR donor with pr_base_sha not on main must be rejected")

                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, "-c", plan_script], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=prebuild", out_file.read_text(encoding="utf-8"))

                # Non-main target in run.pull_requests must also be rejected even if compare passes.
                set_json(f"/repos/{repo}/compare/{pr_base_sha}...main?per_page=1", {"status": "ahead"})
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
                                        "base": {
                                            "ref": "other-branch",
                                            "repo": {"id": 1, "name": "hya", "url": f"https://api.github.com/repos/{repo}"},
                                        }
                                    }
                                ],
                            }
                        ]
                    },
                )
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "PR targeting non-main base.ref must be rejected")

                # Orphaned PR commit returning HTTP 422 in plan-classify must NOT crash plan!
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
                res = subprocess.run([sys.executable, "-c", plan_script], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, f"HTTP 422 on orphaned donor commit must not crash plan: {res.stderr}")
                self.assertIn("mode=prebuild", out_file.read_text(encoding="utf-8"))

                # Now restore live GitHub API pull_requests shape targeting main + pr_base_sha on main -> BOTH accept!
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
                                        "base": {
                                            "ref": "main",
                                            "repo": {"id": 1, "name": "hya", "url": f"https://api.github.com/repos/{repo}"},
                                        }
                                    }
                                ],
                            }
                        ]
                    },
                )
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(donor_ready.exists())
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 501)
                # Finding 1 + 4: dist/ must contain ONLY the 14 expected files (NO build-provenance-*.json!).
                dist_files = sorted(os.listdir(tmp_path / "dist"))
                self.assertEqual(len(dist_files), 14, dist_files)
                self.assertFalse(any("build-provenance" in f for f in dist_files), dist_files)
                self.assertEqual(len((tmp_path / "dist/SHA256SUMS").read_text(encoding="utf-8").splitlines()), 6)
                self.assertEqual(len((tmp_path / "dist/ABI-SDK-SHA256SUMS").read_text(encoding="utf-8").splitlines()), 9)

                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, "-c", plan_script], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=skip", out_file.read_text(encoding="utf-8"))

                # When exact tag already exists: Cargo.lock change -> warm-cache; docs-only -> skip.
                set_json(f"/repos/{repo}/git/ref/tags/v0.64.0", {"ref": "refs/tags/v0.64.0"})
                set_json(f"/repos/{repo}/compare/{'c' * 40}...{sha}", {"files": [{"filename": "Cargo.lock"}]})
                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, "-c", plan_script], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=warm-cache", out_file.read_text(encoding="utf-8"))
                set_json(f"/repos/{repo}/compare/{'c' * 40}...{sha}", {"files": [{"filename": "docs/guide/intro.md"}]})
                out_file.write_text("", encoding="utf-8")
                res = subprocess.run([sys.executable, "-c", plan_script], cwd=tmp, env=plan_env, capture_output=True, text=True, check=False)
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertIn("mode=skip", out_file.read_text(encoding="utf-8"))

                # --- Finding 4 PoC: wrong kit/SDK filename or corrupted checksum rejected ---
                # In fast-donor-acquire -> discards bad donor cleanly (non-fatal fallback).
                donor_ready.unlink()
                seed_donor_artifacts(
                    501,
                    event_name="pull_request",
                    pr_base_sha=pr_base_sha,
                    override_kit_name="hya-abi-v3-kit-2.9.9-x86_64-unknown-linux-gnu.tar.gz",
                )
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "donor with mismatched ABI kit filename must be rejected")
                self.assertFalse((tmp_path / "dist").exists())

                # In fallback-prepare-and-verify -> exact manifest mismatch or corruption is FATAL (exit != 0)!
                fb_dir = tmp_path / "fallback_case"
                fb_dir.mkdir()
                for t in targets:
                    _, files = self._build_target_zip(t, wf_sha256=wf_sha256, tree_sha=tree)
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
                    [sys.executable, "-c", fallback_prep_script, "0.64.0", str(meta_env)],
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

                # Corrupt one archive byte in fallback -> MUST fail fatally!
                corrupt_target = fb_dir / "artifacts/release-assets-x86_64-unknown-linux-gnu/hya-0.64.0-x86_64-unknown-linux-gnu.tar.xz"
                corrupt_target.write_bytes(corrupt_target.read_bytes() + b"X")
                res = subprocess.run(
                    [sys.executable, "-c", fallback_prep_script, "0.64.0", str(meta_env)],
                    cwd=fb_dir,
                    env=fb_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(res.returncode, 0, "corrupted fallback archive must fail fatally")
                self.assertIn("digest mismatch", res.stderr)

                # --- Finding 5 PoC: warm-cache / skipped / failed active runs & tag runs rejected in 0s ---
                seed_common("0.64.0")
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&status=completed&per_page=100", {"workflow_runs": []})
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1",
                    {
                        "workflow_runs": [
                            {
                                "id": 610,
                                "head_sha": sha,
                                "head_branch": "v0.64.0",  # tag run MUST be excluded!
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "completed",
                                "conclusion": "success",
                            }
                        ]
                    },
                )
                seed_donor_artifacts(610, event_name="push")
                set_json(
                    f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&per_page=30",
                    {
                        "workflow_runs": [
                            {
                                "id": 611,
                                "head_sha": sha,
                                "head_branch": "main",
                                "head_repository": {"full_name": repo},
                                "event": "push",
                                "status": "in_progress",
                            },
                            {
                                "id": 612,
                                "head_sha": sha,
                                "head_branch": "main",
                                "head_repository": {"full_name": repo},
                                "event": "schedule",
                                "status": "in_progress",
                            },
                            {
                                "id": 613,
                                "head_sha": sha,
                                "head_branch": "main",
                                "head_repository": {"full_name": repo},
                                "event": "workflow_dispatch",
                                "status": "in_progress",
                            },
                        ]
                    },
                )
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?per_page=100", {"workflow_runs": []})
                # Run 611: warm-cache run (Mode prebuild step skipped!)
                set_json(
                    f"/repos/{repo}/actions/runs/611/jobs?per_page=100",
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
                # Run 612: mode=skip run (plan completed, all build jobs skipped)
                set_json(
                    f"/repos/{repo}/actions/runs/612/jobs?per_page=100",
                    {
                        "jobs": [
                            {"name": "plan release build", "status": "completed", "conclusion": "success", "steps": []},
                            {"name": "build", "status": "completed", "conclusion": "skipped", "steps": []},
                        ]
                    },
                )
                # Run 613: one build job already failed
                set_json(
                    f"/repos/{repo}/actions/runs/613/jobs?per_page=100",
                    {
                        "jobs": [
                            {"name": "plan release build", "status": "completed", "conclusion": "success", "steps": []},
                            {"name": "build x86_64-unknown-linux-gnu", "status": "completed", "conclusion": "failure", "steps": []},
                            {"name": "build aarch64-apple-darwin", "status": "in_progress", "conclusion": None, "steps": []},
                        ]
                    },
                )
                t0 = time.monotonic()
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env={**donor_env, "DONOR_POLL_TIMEOUT_SECONDS": "30", "DONOR_POLL_INTERVAL_SECONDS": "10"},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                elapsed = time.monotonic() - t0
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "tag run and non-producer active runs must not be waited on or accepted")
                self.assertLess(elapsed, 3.0, f"non-producer runs must reject immediately (took {elapsed:.2f}s)")

                # --- Finding 6 PoC: HTTP 410 Gone artifact download discards donor & falls back cleanly ---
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
                # Run 701 lists 3 live artifacts, but one returns HTTP 410 Gone at download time!
                seed_donor_artifacts(701, event_name="push")
                routes["/downloads/run-701/release-assets-aarch64-apple-darwin.zip"] = (410, b'{"message":"Gone"}')
                seed_donor_artifacts(702, event_name="schedule")
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 702)

                # If ONLY run 701 (410 Gone) exists, fast-donor-acquire exits 0 with no donor_ready -> fallback runs!
                donor_ready.unlink()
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
                            }
                        ]
                    },
                )
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1", {"workflow_runs": []})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?head_sha={sha}&per_page=30", {"workflow_runs": []})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?per_page=100", {"workflow_runs": []})
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(donor_ready.exists(), "410 Gone on sole donor must cleanly fall back (exit 0, no donor_ready)")

                # --- Finding 7 PoC 1: Exact-SHA hit makes ZERO commits/<sha> and ZERO paginated runs calls ---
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
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 750)
                self.assertFalse(any("/commits/" in p for p in get_log), f"exact-SHA hit must make 0 commits/<sha> calls: {get_log}")
                self.assertFalse(any("&page=" in p for p in get_log), f"exact-SHA hit must not paginate runs: {get_log}")

                # --- Finding 7 PoC 2: Squash-merge donor beyond 35 distinct SHAs (and page 2!) is NOT dropped ---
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
                    # Give first 35 runs live artifacts for OTHER trees to prove NO 30-SHA cutoff!
                    if idx < 35:
                        set_json(f"/repos/{repo}/commits/{dummy_sha}", {"commit": {"tree": {"sha": f"{idx + 1:040x}"}}})
                        seed_donor_artifacts(rid, event_name="push")
                    else:
                        set_json(f"/repos/{repo}/actions/runs/{rid}/artifacts?per_page=30", {"artifacts": []})
                set_json(f"/repos/{repo}/actions/workflows/release.yml/runs?status=completed&per_page=100&page=1", {"workflow_runs": page1_runs})
                # Put the real squash-merge PR donor on page 2!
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
                            }
                        ]
                    },
                )
                seed_donor_artifacts(9001, event_name="pull_request", pr_base_sha=pr_base_sha)
                res = subprocess.run(
                    [sys.executable, "-c", donor_acquire_script, str(donor_ready)],
                    cwd=tmp,
                    env=donor_env,
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(json.loads(donor_ready.read_text(encoding="utf-8"))["run_id"], 9001)
        finally:
            server.shutdown()
            server.server_close()

    def test_release_publisher_draft_atomic_noop_and_semver_latest(self) -> None:
        """Findings 2 & 3 PoC tests: draft-safe atomic publish, idempotent no-op, semver-aware make_latest."""
        scripts = self._extract_release_scripts()
        publisher_script = scripts["release-publisher"][0]
        repo = "chrono-foundry/hya"
        targets = (
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
        )

        state: dict[str, object] = {
            "releases": [],
            "next_release_id": 100,
            "next_asset_id": 1000,
            "mutations": [],
            "upload_order": [],
            "fail_upload_name": None,
            "force_patch_draft": None,
        }
        lock = threading.Lock()

        class MockReleaseHandler(http.server.BaseHTTPRequestHandler):
            def _send_json(self, status: int, payload: object) -> None:
                data = json.dumps(payload).encode("utf-8") if payload is not None else b""
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                if data:
                    self.wfile.write(data)

            def do_GET(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                qs = urllib.parse.parse_qs(parsed.query)
                with lock:
                    if parsed.path == f"/repos/{repo}/releases":
                        page = int(qs.get("page", ["1"])[0])
                        per_page = int(qs.get("per_page", ["100"])[0])
                        start = (page - 1) * per_page
                        self._send_json(200, state["releases"][start : start + per_page])
                        return
                    m = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/(\d+)", parsed.path)
                    if m:
                        rid = int(m.group(1))
                        rel = next((r for r in state["releases"] if r["id"] == rid), None)
                        if rel is None:
                            self._send_json(404, {"message": "Not Found"})
                        else:
                            self._send_json(200, rel)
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
                        state["releases"].append(rel)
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
                        }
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
                        rel = next((r for r in state["releases"] if r["id"] == rid), None)
                        if rel is None:
                            self._send_json(404, {"message": "Not Found"})
                            return
                        rel.update(
                            {
                                "name": req.get("name", rel["name"]),
                                "body": req.get("body", rel["body"]),
                                "draft": state["force_patch_draft"] if state["force_patch_draft"] is not None else req["draft"],
                                "prerelease": req["prerelease"],
                                "make_latest": req.get("make_latest"),
                            }
                        )
                        state["mutations"].append(("PATCH", parsed.path, req))
                        self._send_json(200, rel)
                        return
                self._send_json(404, {"message": "Not Found"})

            def do_DELETE(self) -> None:
                parsed = urllib.parse.urlsplit(self.path)
                with lock:
                    m = re.fullmatch(rf"/repos/{re.escape(repo)}/releases/assets/(\d+)", parsed.path)
                    if m:
                        aid = int(m.group(1))
                        for rel in state["releases"]:
                            rel["assets"] = [a for a in rel["assets"] if a["id"] != aid]
                        state["mutations"].append(("DELETE", parsed.path, aid))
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
            def seed_dist(dist_dir: pathlib.Path, version: str, abi_version: str = "3.0.0", sdk_version: str = "0.1.0") -> None:
                dist_dir.mkdir(parents=True, exist_ok=True)
                data_names = ["SHA256SUMS", "ABI-SDK-SHA256SUMS"]
                sig_names = ["SHA256SUMS.sigstore.json"]
                for t in targets:
                    kit = f"hya-abi-v3-kit-{abi_version}-{t}.tar.gz"
                    sdk = f"hya-abi-v3-sdk-{sdk_version}-{t}.tar.gz"
                    data_names.extend([f"hya-{version}-{t}.tar.xz", kit, sdk, f"abi-manifest-{t}.json"])
                    sig_names.extend([f"{kit}.sigstore.json", f"{sdk}.sigstore.json"])
                for name in data_names:
                    (dist_dir / name).write_bytes(f"data:{version}:{name}".encode("utf-8"))
                for name in sig_names:
                    (dist_dir / name).write_bytes(f'{{"bundle":"{version}:{name}"}}\n'.encode("utf-8"))

            def run_pub(
                workdir: pathlib.Path,
                *,
                version: str,
                mode_args: list[str],
            ) -> subprocess.CompletedProcess[str]:
                env = {
                    **os.environ,
                    "GITHUB_API_URL": base,
                    "GITHUB_REPOSITORY": repo,
                    "GITHUB_REF_NAME": f"v{version}",
                    "GITHUB_SHA": "a" * 40,
                    "VERSION": version,
                    "ABI_VERSION": "3.0.0",
                    "SDK_VERSION": "0.1.0",
                    "GH_TOKEN": "tok",
                    "UPLOAD_RETRY_SLEEP_SECONDS": "0.01",
                }
                return subprocess.run(
                    [sys.executable, "-c", publisher_script, *mode_args],
                    cwd=workdir,
                    env=env,
                    capture_output=True,
                    text=True,
                    check=False,
                )

            with tempfile.TemporaryDirectory() as tmp:
                tmp_path = pathlib.Path(tmp)
                (tmp_path / "RELEASE_NOTES.md").write_text("# 0.64.0\n\nNotes.\n", encoding="utf-8")
                seed_dist(tmp_path / "dist", "0.64.0")

                # Seed older stable v0.63.0 + higher prerelease v0.65.0-rc.1 + higher draft v0.65.0.
                state["releases"] = [
                    {"id": 10, "tag_name": "v0.63.0", "draft": False, "prerelease": False, "assets": []},
                    {"id": 11, "tag_name": "v0.65.0-rc.1", "draft": False, "prerelease": True, "assets": []},
                    {"id": 12, "tag_name": "v0.65.0", "draft": True, "prerelease": False, "assets": []},
                ]

                # 1. Fresh stable publish: creates draft first, uploads 14 data files BEFORE 7 sigstore files,
                #    then atomically PATCHes draft=false with make_latest="true".
                res = run_pub(tmp_path, version="0.64.0", mode_args=["--publish"])
                self.assertEqual(res.returncode, 0, res.stderr)
                post_call = next(m for m in state["mutations"] if m[0] == "POST")
                self.assertTrue(post_call[2]["draft"], "new release must be created as draft=true first")
                self.assertEqual(len(state["upload_order"]), 21)
                first_sig_idx = min(i for i, n in enumerate(state["upload_order"]) if n.endswith(".sigstore.json"))
                last_data_idx = max(i for i, n in enumerate(state["upload_order"]) if not n.endswith(".sigstore.json"))
                self.assertLess(last_data_idx, first_sig_idx, "data files must finish uploading before .sigstore.json files")
                patch_call = next(m for m in state["mutations"] if m[0] == "PATCH")
                self.assertFalse(patch_call[2]["draft"])
                self.assertFalse(patch_call[2]["prerelease"])
                self.assertEqual(patch_call[2]["make_latest"], "true")

                # 2. Idempotent NO-OP on already-complete public release: ZERO mutating HTTP requests!
                state["mutations"].clear()
                noop_marker = tmp_path / "noop.txt"
                res = run_pub(tmp_path, version="0.64.0", mode_args=["--check-noop", str(noop_marker)])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertTrue(noop_marker.exists())
                self.assertEqual(state["mutations"], [])
                res = run_pub(tmp_path, version="0.64.0", mode_args=["--publish"])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(state["mutations"], [], "idempotent rerun must NOT delete, upload, or patch anything")

                # 3. Semver-aware make_latest: publishing older stable tag v0.62.0 when v0.64.0 exists -> make_latest="false"!
                old_dir = tmp_path / "v062"
                old_dir.mkdir()
                (old_dir / "RELEASE_NOTES.md").write_text("# 0.62.0\n\nBackport.\n", encoding="utf-8")
                seed_dist(old_dir / "dist", "0.62.0")
                state["mutations"].clear()
                state["upload_order"].clear()
                res = run_pub(old_dir, version="0.62.0", mode_args=["--publish"])
                self.assertEqual(res.returncode, 0, res.stderr)
                patch_call = next(m for m in state["mutations"] if m[0] == "PATCH")
                self.assertEqual(patch_call[2]["make_latest"], "false", "older stable release must NOT steal latest")

                # 4. Upload failure leaves new release as unpublished draft (never calls PATCH draft=false)!
                fail_dir = tmp_path / "v066"
                fail_dir.mkdir()
                (fail_dir / "RELEASE_NOTES.md").write_text("# 0.66.0\n\nNotes.\n", encoding="utf-8")
                seed_dist(fail_dir / "dist", "0.66.0")
                state["mutations"].clear()
                state["fail_upload_name"] = "SHA256SUMS.sigstore.json"
                res = run_pub(fail_dir, version="0.66.0", mode_args=["--publish"])
                self.assertNotEqual(res.returncode, 0, "upload failure must fail fatally")
                self.assertFalse(any(m[0] == "PATCH" for m in state["mutations"]), "failed upload must never publish draft")
                draft_rel = next(r for r in state["releases"] if r["tag_name"] == "v0.66.0")
                self.assertTrue(draft_rel["draft"])

                # 5. Retrying the draft resumes without re-uploading matching data assets, then publishes atomically!
                state["fail_upload_name"] = None
                state["mutations"].clear()
                state["upload_order"].clear()
                res = run_pub(fail_dir, version="0.66.0", mode_args=["--publish"])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertFalse(any(m[0] == "POST" for m in state["mutations"]), "must reuse existing draft instead of creating a duplicate")
                self.assertFalse(
                    any(not n.endswith(".sigstore.json") for n in state["upload_order"]),
                    f"already-matching deterministic data files must be skipped on draft resume: {state['upload_order']}",
                )
                self.assertFalse(draft_rel["draft"])

                # 6. Prerelease tag sets prerelease=True and make_latest="false", and pagination discovers
                #    existing releases on page 2 (>100 releases).
                pre_dir = tmp_path / "v068rc1"
                pre_dir.mkdir()
                (pre_dir / "RELEASE_NOTES.md").write_text("# 0.68.0-rc.1\n\nRC.\n", encoding="utf-8")
                seed_dist(pre_dir / "dist", "0.68.0-rc.1")
                for filler in range(105):
                    state["releases"].append(
                        {"id": 500 + filler, "tag_name": f"v0.1.{filler}", "draft": False, "prerelease": False, "assets": []}
                    )
                state["mutations"].clear()
                res = run_pub(pre_dir, version="0.68.0-rc.1", mode_args=["--publish"])
                self.assertEqual(res.returncode, 0, res.stderr)
                patch_call = next(m for m in state["mutations"] if m[0] == "PATCH")
                self.assertTrue(patch_call[2]["prerelease"])
                self.assertEqual(patch_call[2]["make_latest"], "false")
                # Rerunning v0.68.0-rc.1 (now on page 2 of /releases) must discover it and no-op!
                state["mutations"].clear()
                res = run_pub(pre_dir, version="0.68.0-rc.1", mode_args=["--publish"])
                self.assertEqual(res.returncode, 0, res.stderr)
                self.assertEqual(state["mutations"], [], "page-2 published release must be discovered and no-op")

                # 7. If PATCH unexpectedly returns draft=True, publisher MUST fail fatally!
                bad_patch_dir = tmp_path / "v067"
                bad_patch_dir.mkdir()
                (bad_patch_dir / "RELEASE_NOTES.md").write_text("# 0.67.0\n\nNotes.\n", encoding="utf-8")
                seed_dist(bad_patch_dir / "dist", "0.67.0")
                state["force_patch_draft"] = True
                res = run_pub(bad_patch_dir, version="0.67.0", mode_args=["--publish"])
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
