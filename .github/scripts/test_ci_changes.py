#!/usr/bin/env python3
"""Unit tests for `.github/scripts/ci_changes.py`."""

from __future__ import annotations

import importlib.util
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import textwrap
import tomllib
import unittest
from unittest import mock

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
        # A release published with GITHUB_TOKEN fires no `release` event, so
        # release.yml calls the smoke itself.
        smoke = repo_text(".github/workflows/install-smoke.yml")
        self.assertRegex(smoke, r"(?m)^  workflow_call:$")
        self.assertNotRegex(smoke, r"(?m)^  release:")
        # Release archives ship no bundles; the profile lands in the registry.
        self.assertIn('test ! -d "$prefix/bundles"', smoke)
        job = job_block(repo_text(".github/workflows/release.yml"), "install-smoke")
        self.assertIn("needs: release\n", job)
        self.assertIn("uses: ./.github/workflows/install-smoke.yml\n", job)

    def test_release_build_requires_tag_on_main_with_green_ci_gate(self) -> None:
        build = job_block(repo_text(".github/workflows/release.yml"), "build")
        self.assertIn("      checks: read\n", build)
        validate = build.split("- name: Validate release tag and metadata\n", 1)[1].split("\n      - ", 1)[0]
        self.assertIn('compare/$GITHUB_SHA...main', validate)
        self.assertIn("check_name=ci-gate", validate)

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
