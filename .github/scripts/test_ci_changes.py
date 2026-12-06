#!/usr/bin/env python3
"""Unit tests for `.github/scripts/ci_changes.py`."""

from __future__ import annotations

import os
import pathlib
import subprocess
import tempfile
import unittest
from unittest import mock

from check_repo_text import package_ring_violations
from check_web import collect_ids, iter_html_refs
from ci_changes import ALL_SCOPES, ScopeResult, classify_paths, main as ci_changes_main, resolve_head_sha


class ClassifyPathsTests(unittest.TestCase):
    def test_pure_website_runs_unified_docs_job_only(self) -> None:
        res = classify_paths(["public/index.html", "public/style.css", "public/assets/hya-logo.png"])
        self.assertEqual(res, ScopeResult(docs=True))
        self.assertFalse(res.rust)
        self.assertFalse(res.frontend)
        self.assertFalse(res.build_bin)
        self.assertFalse(res.tui)

    def test_pure_docs_only_runs_docs(self) -> None:
        res = classify_paths(["docs/guide/workflows.md", "docs/site/astro.config.mjs"])
        self.assertEqual(res, ScopeResult(docs=True))
        self.assertFalse(res.build_bin)
        self.assertFalse(res.tui)

    def test_pure_meta_docs_skip_everything(self) -> None:
        res = classify_paths([
            "README.md",
            "AGENTS.md",
            ".agents/spec/index.md",
            ".planning/note.md",
            ".github/workflows/install-smoke.yml",
        ])
        self.assertEqual(res, ScopeResult())
        self.assertFalse(res.build_bin)
        self.assertFalse(res.tui)

    def test_pure_frontend_skips_rust_heavy_jobs_but_runs_build_bin_and_tui(self) -> None:
        res = classify_paths([
            "packages/hya-tui/src/app.tsx",
            "packages/hya-tui/package.json",
            "packages/hya-tui-web/src/main.ts",
            "packages/hya-tui-web/package.json",
            "packages/hya-tui-sdk/src/main.ts",
            "packages/hya-tui-sdk/package.json",
        ])
        self.assertEqual(res, ScopeResult(frontend=True))
        self.assertTrue(res.build_bin)
        self.assertTrue(res.tui)
        self.assertFalse(res.rust)

    def test_unknown_package_manifest_fails_safe_to_rust_and_frontend(self) -> None:
        res = classify_paths(["packages/hya-new-client/package.json"])
        self.assertTrue(res.rust)
        self.assertTrue(res.frontend)

    def test_pure_rust_internal_runs_rust_and_tui_but_skips_frontend(self) -> None:
        for paths in [
            ["crates/hya-e2e/src/lib.rs", "crates/xtask/src/main.rs"],
            ["crates/hya-backend/src/store/mod.rs"],
            ["crates/hya-backend/src/engine/mod.rs"],
            ["crates/hya-backend/src/provider/anthropic.rs"],
            ["crates/hya-backend/src/main.rs"],
        ]:
            with self.subTest(paths=paths):
                res = classify_paths(paths)
                self.assertEqual(res, ScopeResult(rust=True))
                self.assertTrue(res.build_bin)
                self.assertTrue(res.tui)
                self.assertFalse(res.frontend)

    def test_backend_contract_crates_trigger_both_rust_and_frontend(self) -> None:
        for path in [
            "crates/hya-backend/src/server/v2/session.rs",
            "crates/hya-api/src/lib.rs",
            "crates/hya-native-v3-wire/src/domain/event.rs",
            "crates/hya-backend/src/frontend.rs",
            "crates/hya-backend/src/plugin/messages.rs",
            "crates/hya-backend/src/tool/permission/mod.rs",
            "crates/hya-backend/tests/fixtures/plugin/hook-wire.json",
            "crates/hya-plugin-bun/adapter/src/main.ts",
            "crates/hya-plugin-claude/adapter/src/main.ts",
            "versions.toml",
            "packages/hya-tui/frontend-version.ts",
            "packages/hya-tui/src/operations.json",
        ]:
            with self.subTest(path=path):
                res = classify_paths([path])
                self.assertTrue(res.rust)
                self.assertTrue(res.frontend)
                self.assertTrue(res.build_bin)
                self.assertTrue(res.tui)

    def test_v2_and_v1_proto_triggers_rust_frontend_and_docs(self) -> None:
        for path in ["proto/hya/v2/session.proto", "proto/hya/v1/session.proto"]:
            with self.subTest(path=path):
                res = classify_paths([path])
                self.assertEqual(res, ScopeResult(rust=True, frontend=True, docs=True))

    def test_native_abi_v3_sources_trigger_rust_and_frontend(self) -> None:
        for path in [
            "proto/hya/native/v3/host.proto",
            "crates/hya-native-v3-wire/include/hya_bundle.h",
        ]:
            with self.subTest(path=path):
                self.assertEqual(classify_paths([path]), ScopeResult(rust=True, frontend=True, abi_v3=True))

    def test_native_abi_matrix_paths(self) -> None:
        for path in [
            "crates/hya-abi-v3-conformance/src/bin/hya-abi-v3-conformance.rs",
            "crates/hya-abi-v3-conformance/tests/it/main.rs",
            "crates/hya-backend/src/tool_loader/v3/conduit/abi.rs",
            "crates/hya-bundle-sdk/src/test_host/conduits.rs",
            "crates/hya-native-v3-wire/src/ffi.rs",
            "crates/hya-backend/src/app/native_v3.rs",
            ".github/scripts/abi-v3-matrix.sh",
            ".github/scripts/abi-v3-release-matrix.py",
            ".github/workflows/release.yml",
            ".github/actions/setup-rust/action.yml",
            "crates/xtask/src/package_abi_v3_sdk.rs",
            "Cargo.lock",
            "rust-toolchain.toml",
        ]:
            with self.subTest(path=path):
                self.assertTrue(classify_paths([path]).abi_v3)
        self.assertFalse(classify_paths(["docs/extend/native-abi-compatibility.md"]).abi_v3)
        self.assertFalse(classify_paths(["crates/hya-backend/src/store/mod.rs"]).abi_v3)

    def test_native_code_mode_triggers_rust_scope(self) -> None:
        res = classify_paths(["crates/hya-backend/src/code_mode/mod.rs"])
        self.assertTrue(res.rust)

    def test_generated_protocol_docs_trigger_rust_and_docs(self) -> None:
        res = classify_paths(["docs/protocol/openapi.json"])
        self.assertEqual(res, ScopeResult(rust=True, docs=True))

    def test_changelog_triggers_rust_for_xtask_validation(self) -> None:
        res = classify_paths(["CHANGELOG.md"])
        self.assertEqual(res, ScopeResult(rust=True))

    def test_ci_workflow_change_runs_all_scopes(self) -> None:
        res = classify_paths([".github/workflows/ci.yml"])
        self.assertEqual(res, ALL_SCOPES)

    def test_docs_workflow_change_runs_docs(self) -> None:
        res = classify_paths([".github/workflows/docs.yml"])
        self.assertEqual(res, ScopeResult(docs=True))

    def test_web_checker_script_runs_docs(self) -> None:
        res = classify_paths([".github/scripts/check_web.py"])
        self.assertEqual(res, ScopeResult(docs=True))

    def test_unknown_file_fails_safe_to_code_checks(self) -> None:
        res = classify_paths(["new-crate/src/lib.rs"])
        self.assertTrue(res.rust)
        self.assertTrue(res.frontend)
        self.assertFalse(res.docs)

    def test_public_schema_triggers_rust_and_docs(self) -> None:
        res = classify_paths(["public/schema/v3/config.json"])
        self.assertEqual(res, ScopeResult(rust=True, docs=True))

    def test_mixed_web_and_docs_skips_code(self) -> None:
        res = classify_paths(["public/index.html", "docs/README.md"])
        self.assertEqual(res, ScopeResult(docs=True))
        self.assertFalse(res.rust)
        self.assertFalse(res.frontend)
        self.assertFalse(res.build_bin)


class HeadShaFallbackTests(unittest.TestCase):
    def test_empty_pr_head_sha_falls_back_to_github_sha(self) -> None:
        self.assertEqual(
            resolve_head_sha({"PR_HEAD_SHA": "", "GITHUB_SHA": "abc123"}),
            "abc123",
        )
        self.assertEqual(
            resolve_head_sha({"PR_HEAD_SHA": "prhead999", "GITHUB_SHA": "abc123"}),
            "prhead999",
        )
        self.assertEqual(resolve_head_sha({"GITHUB_SHA": "abc123"}), "abc123")

    def test_push_event_with_empty_pr_head_sha_classifies_docs_only_commit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp) / "repo"
            repo.mkdir()
            out_file = pathlib.Path(tmp) / "github_output.txt"

            def git(*args: str) -> str:
                return subprocess.check_output(["git", *args], cwd=repo, text=True).strip()

            git("init", "-b", "main")
            git("config", "user.email", "ci@example.com")
            git("config", "user.name", "CI")
            (repo / "README.md").write_text("init\n", encoding="utf-8")
            (repo / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "chore: init")
            before_sha = git("rev-parse", "HEAD")

            (repo / "docs").mkdir()
            (repo / "docs/page.md").write_text("# Doc\n", encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "docs: add page")
            head_sha = git("rev-parse", "HEAD")

            env = {
                **os.environ,
                "GITHUB_EVENT_NAME": "push",
                "PR_BASE_SHA": "",
                "PR_HEAD_SHA": "",
                "GITHUB_SHA": head_sha,
                "PUSH_BEFORE_SHA": before_sha,
                "GITHUB_OUTPUT": str(out_file),
            }
            orig_cwd = os.getcwd()
            try:
                os.chdir(repo)
                with mock.patch.dict(os.environ, env, clear=True):
                    rc = ci_changes_main([])
            finally:
                os.chdir(orig_cwd)

            self.assertEqual(rc, 0)
            outputs = dict(
                line.split("=", 1)
                for line in out_file.read_text(encoding="utf-8").splitlines()
                if "=" in line
            )
            rust_hash = outputs.pop("rust_hash")
            self.assertEqual(len(rust_hash), 32)
            self.assertEqual(
                outputs,
                {
                    "rust": "false",
                    "frontend": "false",
                    "build_bin": "false",
                    "tui": "false",
                    "docs": "true",
                    "abi_v3": "false",
                },
            )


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


if __name__ == "__main__":
    unittest.main()
