#!/usr/bin/env python3
"""Shared CI helpers for `.github/workflows/release.yml`.

Requires only Python 3.10+ stdlib plus `openssl` / `cosign` CLI when verifying
or creating Sigstore bundles. Do not import `tomllib` (Python 3.11+ only).
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import datetime
import hashlib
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
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from typing import Any

TARGETS = (
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin",
)
REQUIRED_ARTIFACTS = tuple(f"release-assets-{t}" for t in TARGETS)
ACTIVE_STATUSES = {"queued", "in_progress", "waiting", "pending", "requested"}
SUM_RE = re.compile(r"^([0-9a-f]{64})  (.+)$")
HEX40_RE = re.compile(r"^[0-9a-fA-F]{40}$")
SHA256_DIGEST_RE = re.compile(r"^sha256:([0-9a-f]{64})$")
TAG_BRANCH_RE = re.compile(r"^v[0-9]+\.[0-9]+\.[0-9]+")
VERSION_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$")
STABLE_TAG_RE = re.compile(r"^v([0-9]+)\.([0-9]+)\.([0-9]+)$")
TAG_RE = re.compile(r"^v([0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?)$")

FULCIO_OID_PREFIX = (1, 3, 6, 1, 4, 1, 57264, 1)
FULCIO_ISSUER_EXPECTED = "https://token.actions.githubusercontent.com"
FULCIO_RUNNER_EXPECTED = "github-hosted"
OFFICIAL_REPO = "chrono-foundry/hya"
OFFICIAL_OWNER_ID = "338064108"  # Matches OfficialPolicy in crates/hya-store/src/bundle_trust/mod.rs
DETERMINISTIC_MTIME = 315532800  # 1980-01-01T00:00:00Z
REQUIRED_FULL_DISPATCH_JOBS = (
    "changes",
    "darwin-lint",
    "build-bin(rust)",
    "frontend",
    "docs",
    "ci-gate",
)
CI_RUST_TESTS_STEP = "workspace unit and integration tests"
CI_PTY_INSTALL_STEP = "install TUI packages for co-located PTY suite"
CI_PTY_PARITY_STEP = "TUI real-PTY parity suite"


class GitHubAPIError(RuntimeError):
    """GitHub REST API HTTP error carrying status code and response detail."""

    def __init__(self, message: str, *, status_code: int, detail: str = "") -> None:
        super().__init__(message)
        self.status_code = status_code
        self.detail = detail


class TagVerificationError(RuntimeError):
    """Raised when the live git tag is missing or points to the wrong commit."""


class CrossHostNoAuthRedirect(urllib.request.HTTPRedirectHandler):
    """Strip GitHub Authorization headers on cross-host redirects (S3/Azure/objects)."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new_req = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new_req is not None:
            old_parts = urllib.parse.urlsplit(req.full_url)
            new_parts = urllib.parse.urlsplit(new_req.full_url)
            if (old_parts.scheme, old_parts.netloc) != (new_parts.scheme, new_parts.netloc):
                new_req.remove_header("Authorization")
        return new_req


class GitHubClient:
    """Thin stdlib GitHub REST client for release workflow steps."""

    def __init__(self, api_url: str, repo: str, token: str) -> None:
        self.api_url = api_url.rstrip("/")
        self.repo = repo
        self.api_base = f"{self.api_url}/repos/{repo}"
        self.token = token
        self.opener = urllib.request.build_opener(CrossHostNoAuthRedirect)

    def _headers(self, accept: str) -> dict[str, str]:
        return {
            "Authorization": f"Bearer {self.token}",
            "Accept": accept,
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "hya-release-workflow",
        }

    def get(
        self,
        path: str,
        *,
        mode: str = "json",
        allow_404: bool = False,
        optional: bool = False,
        full_url: str | None = None,
        accept: str | None = None,
        timeout: int = 30,
    ) -> Any:
        url = full_url if full_url is not None else f"{self.api_base}/{path}"
        if accept is None:
            accept = (
                "application/vnd.github.raw+json"
                if mode in ("text", "bytes")
                else "application/vnd.github+json"
            )
        req = urllib.request.Request(url, headers=self._headers(accept))
        try:
            with self.opener.open(req, timeout=timeout) as resp:
                raw = resp.read()
        except urllib.error.HTTPError as exc:
            if optional or (allow_404 and exc.code == 404):
                return None
            detail = exc.read().decode("utf-8", errors="replace")
            raise GitHubAPIError(
                f"GitHub API GET {path or url} failed ({exc.code}): {detail}",
                status_code=exc.code,
                detail=detail,
            ) from exc
        except urllib.error.URLError:
            if optional:
                return None
            raise
        if mode == "bytes":
            return raw
        text = raw.decode("utf-8")
        return text if mode == "text" else json.loads(text)

    def request(
        self,
        method: str,
        path: str | None,
        *,
        payload: Any = None,
        full_url: str | None = None,
        raw_bytes: bytes | None = None,
        content_type: str | None = None,
        allow_404: bool = False,
        timeout: int = 60,
    ) -> Any:
        url = full_url if full_url is not None else f"{self.api_base}/{path}"
        headers = self._headers("application/vnd.github+json")
        data: bytes | None = None
        if raw_bytes is not None:
            data = raw_bytes
            headers["Content-Type"] = content_type or "application/octet-stream"
            headers["Content-Length"] = str(len(raw_bytes))
        elif payload is not None:
            data = json.dumps(payload).encode("utf-8")
            headers["Content-Type"] = "application/json"
        req = urllib.request.Request(url, data=data, headers=headers, method=method)
        try:
            with self.opener.open(req, timeout=timeout) as resp:
                body = resp.read()
                if not body:
                    return None
                return json.loads(body.decode("utf-8"))
        except urllib.error.HTTPError as exc:
            if allow_404 and exc.code == 404:
                return None
            detail = exc.read().decode("utf-8", errors="replace")
            raise GitHubAPIError(
                f"GitHub API {method} {url} failed ({exc.code}): {detail}",
                status_code=exc.code,
                detail=detail,
            ) from exc


def client_from_env() -> GitHubClient:
    return GitHubClient(
        api_url=os.environ["GITHUB_API_URL"],
        repo=os.environ["GITHUB_REPOSITORY"],
        token=os.environ["GH_TOKEN"],
    )


# ---------------------------------------------------------------------------
# TOML / Version / Checksum / Asset Helpers
# ---------------------------------------------------------------------------


def parse_toml_section_value(text: str, section: str | None, key: str) -> str | None:
    in_section = section is None
    for raw_line in text.splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            in_section = line[1:-1].strip() == section
            continue
        if in_section:
            m = re.match(rf'^{re.escape(key)}\s*=\s*"([^"]+)"', line)
            if m:
                return m.group(1)
    return None


def resolve_crate_version(root_cargo: str, crate_cargo: str) -> str | None:
    direct = parse_toml_section_value(crate_cargo, "package", "version")
    if direct is not None:
        return direct
    in_pkg = False
    uses_workspace = False
    for raw_line in crate_cargo.splitlines():
        line = raw_line.split("#", 1)[0].strip()
        if line.startswith("[") and line.endswith("]"):
            in_pkg = line[1:-1].strip() == "package"
            continue
        if in_pkg and (
            re.match(r"^version\.workspace\s*=\s*true\b", line)
            or re.match(r"^version\s*=\s*\{[^}]*\bworkspace\s*=\s*true\b", line)
        ):
            uses_workspace = True
            break
    if uses_workspace:
        return parse_toml_section_value(root_cargo, "workspace.package", "version")
    return None


def semver_core(v: str) -> tuple[int, ...]:
    return tuple(int(part) for part in v.split("-", 1)[0].split("."))


def sha256_file(path: str | os.PathLike[str]) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def parse_checksum_text(text: str, label: str, expected_names: tuple[str, ...] | list[str]) -> tuple[dict[str, str], list[str]]:
    lines = text.splitlines()
    if len(lines) != len(expected_names):
        raise ValueError(f"{label}: expected {len(expected_names)} lines, got {len(lines)}")
    parsed: dict[str, str] = {}
    for line in lines:
        m = SUM_RE.match(line)
        if not m:
            raise ValueError(f"{label}: malformed checksum line {line!r}")
        digest, name = m.group(1), m.group(2)
        if name in parsed:
            raise ValueError(f"{label}: duplicate entry {name!r}")
        parsed[name] = digest
    if set(parsed.keys()) != set(expected_names):
        raise ValueError(f"{label}: entry mismatch {sorted(parsed.keys())} != {sorted(expected_names)}")
    return parsed, lines


def parse_checksum_file(path: str, expected_names: tuple[str, ...] | list[str]) -> tuple[dict[str, str], list[str]]:
    if not os.path.isfile(path):
        raise ValueError(f"missing checksum file {path}")
    with open(path, "r", encoding="utf-8") as fh:
        return parse_checksum_text(fh.read(), path, expected_names)


def expected_asset_groups(
    version: str, abi_version: str, sdk_version: str
) -> tuple[list[str], list[tuple[str, str]]]:
    data_files = ["SHA256SUMS", "ABI-SDK-SHA256SUMS"]
    sig_pairs: list[tuple[str, str]] = [("SHA256SUMS.sigstore.json", "SHA256SUMS")]
    for t in TARGETS:
        kit = f"hya-abi-v3-kit-{abi_version}-{t}.tar.gz"
        sdk = f"hya-abi-v3-sdk-{sdk_version}-{t}.tar.gz"
        data_files.extend(
            [
                f"hya-{version}-{t}.tar.xz",
                kit,
                sdk,
                f"abi-manifest-{t}.json",
            ]
        )
        sig_pairs.append((f"{kit}.sigstore.json", kit))
        sig_pairs.append((f"{sdk}.sigstore.json", sdk))
    return data_files, sig_pairs


def render_release_notes(changelog: str, version: str) -> str:
    footer = (
        "\nInstall or update this release with:\n\n"
        "```sh\n"
        f"curl -fsSL https://hya.ed-aisys.com/install.sh | sh -s -- --version {version}\n"
        "```\n\n"
        "Without `--version` the installer installs the latest stable release.\n"
    )
    return changelog + footer


def content_type_for(name: str) -> str:
    if name.endswith(".json"):
        return "application/json"
    if name.endswith(".tar.gz"):
        return "application/gzip"
    if name.endswith(".tar.xz"):
        return "application/x-xz"
    return "application/octet-stream"


def assets_by_name(release: dict[str, Any]) -> dict[str, list[dict[str, Any]]]:
    grouped: dict[str, list[dict[str, Any]]] = {}
    for asset in release.get("assets", []):
        grouped.setdefault(asset.get("name", ""), []).append(asset)
    return grouped


def _lifecycle_release_minor(release: Any) -> int | None:
    if not isinstance(release, str) or not release.startswith("0.") or not release.endswith(".0"):
        return None
    digits = release[2:-2]
    if not digits or not digits.isdigit():
        return None
    minor = int(digits)
    return minor if digits == str(minor) else None


def _lifecycle_status(entry: dict[str, Any], host_minor: int, *, force_retired: bool = False) -> str:
    if force_retired or bool(entry.get("retired", False)):
        return "retired"
    rem = _lifecycle_release_minor(entry.get("remove_after"))
    if rem is not None:
        return "removable" if host_minor > rem else "deprecated"
    return "active"


def _json_strict_equal(a: Any, b: Any) -> bool:
    """Deep JSON equality that rejects Python's bool/int conflation (True == 1)."""
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        if a.keys() != b.keys():
            return False
        return all(_json_strict_equal(a[k], b[k]) for k in a)
    if isinstance(a, list):
        if len(a) != len(b):
            return False
        return all(_json_strict_equal(x, y) for x, y in zip(a, b))
    return a == b


def reconstruct_expected_abi_manifest(
    ledger: dict[str, Any],
    *,
    target: str,
    version: str,
    abi_version: str,
) -> dict[str, Any]:
    """Reconstruct exact expected standalone `abi-manifest-<target>.json` from `lifecycle.json`.

    Mirrors `print_abi_info` in `crates/hya-backend/src/lib.rs` (minus `hya_version`)
    and `Lifecycle::status` in `crates/hya-native-v3-wire/src/lifecycle.rs`.
    """
    if not isinstance(ledger, dict):
        raise ValueError("lifecycle.json is not a JSON object")
    raw_ifaces = ledger.get("interfaces")
    if not isinstance(raw_ifaces, list) or not raw_ifaces:
        raise ValueError("lifecycle.json missing non-empty interfaces list")

    core_parts = version.split("-", 1)[0].split("+", 1)[0].split(".")
    if len(core_parts) != 3 or not all(p.isdigit() for p in core_parts):
        raise ValueError(f"invalid host semver {version!r}")
    host_minor = int(core_parts[1])

    interfaces: dict[str, int] = {}
    revisions: dict[str, int] = {}
    interface_table: list[dict[str, Any]] = []

    def mk_row(entry: dict[str, Any], *, force_retired: bool) -> dict[str, Any]:
        if not isinstance(entry, dict):
            raise ValueError("lifecycle.json entry is not a JSON object")
        name = entry.get("name")
        eid = entry.get("id")
        rev = entry.get("revision")
        intro = entry.get("introduced_in")
        retired = entry.get("retired", False)
        if (
            not isinstance(name, str)
            or not name
            or isinstance(eid, bool)
            or not isinstance(eid, int)
            or isinstance(rev, bool)
            or not isinstance(rev, int)
            or not isinstance(intro, str)
            or not isinstance(retired, bool)
        ):
            raise ValueError(f"malformed lifecycle.json entry: {entry!r}")
        dep = entry.get("deprecated_in", None)
        rem = entry.get("remove_after", None)
        if dep is not None and not isinstance(dep, str):
            raise ValueError(f"malformed lifecycle.json deprecated_in: {dep!r}")
        if rem is not None and not isinstance(rem, str):
            raise ValueError(f"malformed lifecycle.json remove_after: {rem!r}")
        return {
            "name": name,
            "id": eid,
            "revision": rev,
            "introduced_in": intro,
            "deprecated_in": dep,
            "remove_after": rem,
            "status": _lifecycle_status(entry, host_minor, force_retired=force_retired),
        }

    for iface in raw_ifaces:
        if not isinstance(iface, dict):
            raise ValueError("lifecycle.json interface entry is not a JSON object")
        iface_retired = bool(iface.get("retired", False))
        row = mk_row(iface, force_retired=False)
        methods = iface.get("methods")
        if not isinstance(methods, list):
            raise ValueError(f"lifecycle.json interface {row['name']!r} missing methods list")
        row["methods"] = [mk_row(m, force_retired=iface_retired) for m in methods]
        interface_table.append(row)
        if not iface_retired:
            interfaces[row["name"]] = row["id"]
            revisions[row["name"]] = row["revision"]

    return {
        "target": target,
        "abi_major": 3,
        "abi_semver": abi_version,
        "interfaces": interfaces,
        "revisions": revisions,
        "interface_table": interface_table,
    }


def verify_target_abi_manifests(
    *,
    target: str,
    standalone_bytes: bytes,
    sdk_tar_gz_bytes: bytes,
    version: str,
    abi_version: str,
    sdk_version: str,
) -> tuple[bool, str]:
    """Cryptographically reconstruct and verify full standalone `abi-manifest-<target>.json`
    against the Sigstore-verified SDK tarball's `abi-manifest.json` and
    `crates/hya-native-v3-wire/src/lifecycle.json`.
    """
    try:
        standalone = json.loads(standalone_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        return False, f"abi-manifest-{target}.json invalid JSON: {exc}"
    if not isinstance(standalone, dict):
        return False, f"abi-manifest-{target}.json is not a JSON object"
    if "hya_version" in standalone:
        return False, f"abi-manifest-{target}.json must not contain 'hya_version'"

    sdk_label = f"hya-abi-v3-sdk-{sdk_version}-{target}.tar.gz"
    try:
        with tarfile.open(fileobj=io.BytesIO(sdk_tar_gz_bytes), mode="r:gz") as tf:
            members = tf.getmembers()
            sdk_matches = [m for m in members if m.name in ("abi-manifest.json", "./abi-manifest.json")]
            if len(sdk_matches) != 1 or not sdk_matches[0].isfile():
                return False, f"{sdk_label}: expected single regular abi-manifest.json, found {len(sdk_matches)}"
            extracted_sdk = tf.extractfile(sdk_matches[0])
            if extracted_sdk is None:
                return False, f"{sdk_label}: failed to extract abi-manifest.json"
            sdk_manifest = json.loads(extracted_sdk.read().decode("utf-8"))

            lc_matches = [
                m
                for m in members
                if m.name
                in (
                    "crates/hya-native-v3-wire/src/lifecycle.json",
                    "./crates/hya-native-v3-wire/src/lifecycle.json",
                )
            ]
            if len(lc_matches) != 1 or not lc_matches[0].isfile():
                return (
                    False,
                    f"{sdk_label}: expected single regular crates/hya-native-v3-wire/src/lifecycle.json, "
                    f"found {len(lc_matches)}",
                )
            extracted_lc = tf.extractfile(lc_matches[0])
            if extracted_lc is None:
                return False, f"{sdk_label}: failed to extract crates/hya-native-v3-wire/src/lifecycle.json"
            ledger = json.loads(extracted_lc.read().decode("utf-8"))
    except (tarfile.TarError, OSError, EOFError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        return False, f"{sdk_label}: failed to read abi-manifest.json or lifecycle.json: {exc}"

    if not isinstance(sdk_manifest, dict):
        return False, f"{sdk_label}: abi-manifest.json is not a JSON object"
    if sdk_manifest.get("target") != target:
        return False, f"{sdk_label}: abi-manifest.json target {sdk_manifest.get('target')!r} != {target!r}"
    sdk_major = sdk_manifest.get("abi_major")
    if isinstance(sdk_major, bool) or sdk_major != 3:
        return False, f"{sdk_label}: abi-manifest.json abi_major {sdk_major!r} != 3"
    if sdk_manifest.get("sdk_version") != sdk_version:
        return False, f"{sdk_label}: abi-manifest.json sdk_version {sdk_manifest.get('sdk_version')!r} != {sdk_version!r}"

    try:
        expected_manifest = reconstruct_expected_abi_manifest(
            ledger, target=target, version=version, abi_version=abi_version
        )
    except ValueError as exc:
        return False, f"{sdk_label}: invalid lifecycle.json: {exc}"

    if not expected_manifest["interfaces"]:
        return False, f"{sdk_label}: lifecycle.json produced empty active interfaces map"
    if expected_manifest["interfaces"].get("hya.native.v3.host.SessionStore") != 1:
        return False, f"{sdk_label}: lifecycle.json SessionStore interface id != 1"
    if (expected_manifest["revisions"].get("hya.native.v3.host.SessionStore") or 0) < 1:
        return False, f"{sdk_label}: lifecycle.json SessionStore revision < 1"

    for shared_key in ("abi_major", "abi_semver", "abi_version", "target", "interfaces", "revisions"):
        if shared_key in sdk_manifest and not _json_strict_equal(
            sdk_manifest[shared_key], expected_manifest.get(shared_key)
        ):
            return (
                False,
                f"{sdk_label}: abi-manifest.json key {shared_key!r} mismatch with expected manifest",
            )

    if not _json_strict_equal(standalone, expected_manifest):
        standalone_keys = set(standalone.keys())
        expected_keys = set(expected_manifest.keys())
        if standalone_keys != expected_keys:
            return (
                False,
                f"abi-manifest-{target}.json keys mismatch: got {sorted(standalone_keys)}, "
                f"expected {sorted(expected_keys)}",
            )
        for key in ("target", "abi_major", "abi_semver", "interfaces", "revisions", "interface_table"):
            if not _json_strict_equal(standalone[key], expected_manifest[key]):
                return (
                    False,
                    f"abi-manifest-{target}.json field {key!r} does not match manifest reconstructed "
                    f"from {sdk_label} lifecycle.json",
                )
        return False, f"abi-manifest-{target}.json does not match manifest reconstructed from {sdk_label}"

    return True, "ok"


def verify_dist_manifests(dist_dir: str, *, version: str, abi_version: str, sdk_version: str) -> None:
    """Verify all 3 standalone `abi-manifest-<target>.json` files against their SDK archives in `dist_dir`."""
    for target in TARGETS:
        manifest_path = os.path.join(dist_dir, f"abi-manifest-{target}.json")
        sdk_path = os.path.join(dist_dir, f"hya-abi-v3-sdk-{sdk_version}-{target}.tar.gz")
        if not os.path.isfile(manifest_path) or os.path.getsize(manifest_path) == 0:
            raise ValueError(f"missing or empty manifest {manifest_path}")
        if not os.path.isfile(sdk_path) or os.path.getsize(sdk_path) == 0:
            raise ValueError(f"missing or empty SDK archive {sdk_path}")
        with open(manifest_path, "rb") as fh:
            standalone_bytes = fh.read()
        with open(sdk_path, "rb") as fh:
            sdk_bytes = fh.read()
        ok, reason = verify_target_abi_manifests(
            target=target,
            standalone_bytes=standalone_bytes,
            sdk_tar_gz_bytes=sdk_bytes,
            version=version,
            abi_version=abi_version,
            sdk_version=sdk_version,
        )
        if not ok:
            raise ValueError(reason)


def assemble_dist_from_artifacts(
    artifacts_dir: str,
    dist_dir: str,
    version: str,
    abi_version: str,
    sdk_version: str,
) -> None:
    shutil.rmtree(dist_dir, ignore_errors=True)
    os.makedirs(dist_dir, exist_ok=True)
    all_sha_lines: list[str] = []
    all_abi_lines: list[str] = []
    expected_dist_files = {"SHA256SUMS", "ABI-SDK-SHA256SUMS"}
    expected_digests: dict[str, str] = {}

    for target in TARGETS:
        directory = os.path.join(artifacts_dir, f"release-assets-{target}")
        if not os.path.isdir(directory):
            raise ValueError(f"missing artifact directory {directory}")
        archive_name = f"hya-{version}-{target}.tar.xz"
        kit_name = f"hya-abi-v3-kit-{abi_version}-{target}.tar.gz"
        sdk_name = f"hya-abi-v3-sdk-{sdk_version}-{target}.tar.gz"
        manifest_name = f"abi-manifest-{target}.json"

        sha_entries, sha_lines = parse_checksum_file(
            os.path.join(directory, f"SHA256SUMS-{target}"),
            (f"./{archive_name}", f"./{kit_name}"),
        )
        abi_entries, abi_lines = parse_checksum_file(
            os.path.join(directory, f"ABI-SDK-SHA256SUMS-{target}"),
            (f"./{sdk_name}", f"./{kit_name}", f"./{manifest_name}"),
        )
        if sha_entries[f"./{kit_name}"] != abi_entries[f"./{kit_name}"]:
            raise ValueError(f"kit digest mismatch between manifests for {target}")

        for fname, expected_hex in (
            (archive_name, sha_entries[f"./{archive_name}"]),
            (kit_name, sha_entries[f"./{kit_name}"]),
            (sdk_name, abi_entries[f"./{sdk_name}"]),
            (manifest_name, abi_entries[f"./{manifest_name}"]),
        ):
            src_path = os.path.join(directory, fname)
            if not os.path.isfile(src_path) or os.path.getsize(src_path) == 0:
                raise ValueError(f"missing or empty asset {src_path}")
            actual_hex = sha256_file(src_path)
            if actual_hex != expected_hex:
                raise ValueError(f"digest mismatch for {src_path}: {actual_hex} != {expected_hex}")
            shutil.copy2(src_path, os.path.join(dist_dir, fname))
            expected_dist_files.add(fname)
            expected_digests[fname] = expected_hex

        all_sha_lines.extend(sha_lines)
        all_abi_lines.extend(abi_lines)

    if len(all_sha_lines) != 6 or len(all_abi_lines) != 9:
        raise ValueError(f"unexpected manifest line counts: {len(all_sha_lines)}, {len(all_abi_lines)}")

    with open(os.path.join(dist_dir, "SHA256SUMS"), "w", encoding="utf-8") as fh:
        fh.write("\n".join(all_sha_lines) + "\n")
    with open(os.path.join(dist_dir, "ABI-SDK-SHA256SUMS"), "w", encoding="utf-8") as fh:
        fh.write("\n".join(all_abi_lines) + "\n")

    actual_dist_files = set(os.listdir(dist_dir))
    if actual_dist_files != expected_dist_files or len(actual_dist_files) != 14:
        raise ValueError(
            f"dist/ file set mismatch: got {sorted(actual_dist_files)}, expected {sorted(expected_dist_files)}"
        )
    for fname, expected_hex in expected_digests.items():
        actual_hex = sha256_file(os.path.join(dist_dir, fname))
        if actual_hex != expected_hex:
            raise ValueError(f"dist/{fname} post-copy digest mismatch")
    verify_dist_manifests(dist_dir, version=version, abi_version=abi_version, sdk_version=sdk_version)


# ---------------------------------------------------------------------------
# Finding 6: Live Git Tag Verification (with annotated tag peeling)
# ---------------------------------------------------------------------------


def resolve_live_tag_sha(client: GitHubClient, tag: str) -> str:
    """Resolve live git tag `tag` (peeling annotated tags) to its target commit SHA."""
    expected_ref = f"refs/tags/{tag}"
    quoted_tag = urllib.parse.quote(tag, safe="")
    data = client.get(f"git/ref/tags/{quoted_tag}", allow_404=True)
    ref_obj: dict[str, Any] | None = None
    if isinstance(data, dict):
        if data.get("ref") == expected_ref:
            ref_obj = data
    elif isinstance(data, list):
        ref_obj = next((item for item in data if isinstance(item, dict) and item.get("ref") == expected_ref), None)

    if ref_obj is None:
        raise TagVerificationError(f"Live git tag '{tag}' no longer exists (retracted)")

    obj = ref_obj.get("object") or {}
    obj_type = obj.get("type")
    obj_sha = obj.get("sha")
    depth = 0
    while obj_type == "tag":
        depth += 1
        if depth > 10 or not isinstance(obj_sha, str) or not HEX40_RE.match(obj_sha):
            raise TagVerificationError(f"Live git tag '{tag}' annotated object chain is invalid")
        tag_obj = client.get(f"git/tags/{obj_sha}", allow_404=True)
        if not isinstance(tag_obj, dict):
            raise TagVerificationError(f"Annotated tag object {obj_sha} for '{tag}' was not found")
        obj = tag_obj.get("object") or {}
        obj_type = obj.get("type")
        obj_sha = obj.get("sha")

    if obj_type != "commit" or not isinstance(obj_sha, str) or not HEX40_RE.match(obj_sha):
        raise TagVerificationError(f"Live git tag '{tag}' resolves to non-commit {obj_type}:{obj_sha}")
    return obj_sha.lower()


def verify_live_tag_sha(client: GitHubClient, tag: str, expected_sha: str) -> str:
    """Verify live git tag still exists and peels to `expected_sha`."""
    obj_sha = resolve_live_tag_sha(client, tag)
    if obj_sha.lower() != expected_sha.lower():
        raise TagVerificationError(
            f"Live git tag '{tag}' resolves to commit:{obj_sha}, expected commit:{expected_sha}"
        )
    return obj_sha


# ---------------------------------------------------------------------------
# Finding 2: Cryptographic Sigstore Bundle & Fulcio Certificate Verification
# ---------------------------------------------------------------------------


def _der_read_tlv(data: bytes, offset: int) -> tuple[int, bytes, int]:
    if offset >= len(data):
        raise ValueError("DER truncated reading tag")
    tag = data[offset]
    offset += 1
    if offset >= len(data):
        raise ValueError("DER truncated reading length")
    first_len = data[offset]
    offset += 1
    if first_len < 0x80:
        length = first_len
    else:
        num_bytes = first_len & 0x7F
        if num_bytes == 0 or offset + num_bytes > len(data):
            raise ValueError("DER indefinite or truncated length")
        length = int.from_bytes(data[offset : offset + num_bytes], "big")
        offset += num_bytes
    end = offset + length
    if end > len(data):
        raise ValueError("DER element exceeds buffer")
    return tag, data[offset:end], end


def _der_iter_sequence(seq_bytes: bytes) -> list[tuple[int, bytes]]:
    items: list[tuple[int, bytes]] = []
    pos = 0
    while pos < len(seq_bytes):
        tag, val, pos = _der_read_tlv(seq_bytes, pos)
        items.append((tag, val))
    return items


def _der_decode_oid(oid_bytes: bytes) -> tuple[int, ...]:
    if not oid_bytes:
        raise ValueError("empty OID")
    first = oid_bytes[0]
    arcs = [first // 40, first % 40]
    val = 0
    in_arc = False
    for b in oid_bytes[1:]:
        in_arc = True
        val = (val << 7) | (b & 0x7F)
        if not (b & 0x80):
            arcs.append(val)
            val = 0
            in_arc = False
    if in_arc:
        raise ValueError("truncated OID arc")
    return tuple(arcs)


def parse_fulcio_extensions(cert_der: bytes) -> dict[int, str]:
    """Parse Fulcio OIDs (1.3.6.1.4.1.57264.1.<suffix>) from an X.509 DER cert.

    Matches `FulcioExtensions::from_certificate_der` in `crates/hya-store/src/bundle_trust/mod.rs`.
    """
    tag, cert_seq, end = _der_read_tlv(cert_der, 0)
    if tag != 0x30 or end != len(cert_der):
        raise ValueError("certificate is not a single DER SEQUENCE")
    cert_items = _der_iter_sequence(cert_seq)
    if len(cert_items) < 3 or cert_items[0][0] != 0x30:
        raise ValueError("invalid X.509 certificate structure")
    tbs_items = _der_iter_sequence(cert_items[0][1])

    exts_wrapper: bytes | None = None
    for item_tag, item_val in tbs_items:
        if item_tag == 0xA3:  # [3] EXPLICIT Extensions
            exts_wrapper = item_val
            break
    if exts_wrapper is None:
        return {}

    ext_seq_tag, ext_seq_bytes, ext_end = _der_read_tlv(exts_wrapper, 0)
    if ext_seq_tag != 0x30 or ext_end != len(exts_wrapper):
        raise ValueError("malformed X.509 extensions wrapper")

    fulcio: dict[int, str] = {}
    for ext_tag, ext_bytes in _der_iter_sequence(ext_seq_bytes):
        if ext_tag != 0x30:
            raise ValueError("malformed X.509 extension element")
        fields = _der_iter_sequence(ext_bytes)
        if len(fields) < 2 or fields[0][0] != 0x06:
            raise ValueError("extension missing OID")
        oid = _der_decode_oid(fields[0][1])
        if len(oid) != len(FULCIO_OID_PREFIX) + 1 or oid[:-1] != FULCIO_OID_PREFIX:
            continue
        suffix = oid[-1]
        if suffix not in (1, 8, 9, 11, 12, 13, 14, 17):
            continue
        if suffix in fulcio:
            raise ValueError(f"duplicate Fulcio extension .{suffix}")
        oct_field = fields[-1]
        if oct_field[0] != 0x04:
            raise ValueError(f"Fulcio extension .{suffix} missing OCTET STRING value")
        raw_val = oct_field[1]
        if suffix == 1:
            fulcio[suffix] = raw_val.decode("utf-8")
        else:
            inner_tag, inner_val, inner_end = _der_read_tlv(raw_val, 0)
            if inner_tag != 0x0C or inner_end != len(raw_val):
                raise ValueError(f"Fulcio extension .{suffix} is not a DER UTF8String")
            fulcio[suffix] = inner_val.decode("utf-8")
    return fulcio


def _der_to_pem(cert_der: bytes) -> bytes:
    b64 = base64.encodebytes(cert_der).decode("ascii")
    return f"-----BEGIN CERTIFICATE-----\n{b64}-----END CERTIFICATE-----\n".encode("ascii")


def resolve_expected_owner_id(
    client: GitHubClient | None,
    repo: str,
    env_owner_id: str | None = None,
) -> str:
    """Resolve expected GitHub repository owner ID for Fulcio OID .1.17 parity with OfficialPolicy."""
    if repo == OFFICIAL_REPO:
        return OFFICIAL_OWNER_ID
    candidate = (env_owner_id if env_owner_id is not None else os.environ.get("GITHUB_REPOSITORY_OWNER_ID", "")).strip()
    if candidate and candidate.isdigit():
        return candidate
    if client is not None:
        repo_meta = client.get("", full_url=client.api_base)
        owner_id = (repo_meta.get("owner") or {}).get("id") if isinstance(repo_meta, dict) else None
        if owner_id is not None and str(owner_id).isdigit():
            return str(owner_id)
    raise RuntimeError(f"cannot resolve expected repository owner ID for {repo!r}")


def verify_sigstore_bundle(
    bundle_bytes: bytes,
    *,
    repo: str,
    tag: str,
    expected_sha: str,
    expected_owner_id: str | None = None,
    blob_bytes: bytes | None = None,
    expected_digest_hex: str | None = None,
    server_url: str = "https://github.com",
    ca_bundle_path: str | None = None,
    use_cosign: bool | None = None,
) -> tuple[bool, str]:
    """Cryptographically verify a Sigstore messageSignature bundle against blob bytes/digest.

    Checks:
      1. Bundle is JSON with `messageSignature` (DSSE rejected) and non-empty `tlogEntries`.
      2. `messageSignature.messageDigest` is SHA2_256 and equals SHA-256 of the blob.
      3. Leaf X.509 certificate Fulcio OIDs match `repo` (.1.12), `expected_owner_id` (.1.17),
         `expected_sha` (.1.13), `refs/tags/<tag>` (.1.14), `release.yml@refs/tags/<tag>` (.1.9),
         `github-hosted` (.1.11), and GitHub Actions OIDC issuer (.1.8).
      4. `openssl` cryptographically verifies `messageSignature.signature` with the leaf
         certificate's public key over the exact blob / SHA-256 digest.
      5. If a CA bundle is provided (or `HYA_SIGSTORE_CA_BUNDLE` is set), verifies the leaf
         certificate chains to that CA.
      6. If `cosign` is available (and `blob_bytes` is provided), verifies the bundle with
         `cosign verify-blob` against Sigstore's trusted root + Rekor v1/v2 + TSA (authenticating
         the exact leaf certificate whose .1.13 and .1.17 extensions were checked in step 3).
    """
    if not isinstance(expected_sha, str) or not HEX40_RE.match(expected_sha):
        return False, f"invalid expected_sha {expected_sha!r}"
    if expected_owner_id is None:
        if repo == OFFICIAL_REPO:
            expected_owner_id = OFFICIAL_OWNER_ID
        else:
            return False, f"expected_owner_id is required for non-official repository {repo!r}"
    if not isinstance(expected_owner_id, str) or not expected_owner_id.isdigit():
        return False, f"invalid expected_owner_id {expected_owner_id!r}"

    if blob_bytes is None and expected_digest_hex is None:
        return False, "neither blob_bytes nor expected_digest_hex provided"

    if blob_bytes is not None:
        actual_digest = hashlib.sha256(blob_bytes).digest()
        if expected_digest_hex is not None and actual_digest.hex() != expected_digest_hex.lower():
            return False, f"blob sha256 {actual_digest.hex()} != expected {expected_digest_hex}"
    else:
        assert expected_digest_hex is not None
        try:
            actual_digest = bytes.fromhex(expected_digest_hex)
        except ValueError:
            return False, f"invalid expected_digest_hex {expected_digest_hex!r}"
        if len(actual_digest) != 32:
            return False, "expected_digest_hex must be 32 bytes"

    try:
        bundle = json.loads(bundle_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        return False, f"invalid bundle JSON: {exc}"
    if not isinstance(bundle, dict):
        return False, "bundle JSON is not an object"
    if "dsseEnvelope" in bundle:
        return False, "DSSE envelopes are rejected; messageSignature required"

    msg_sig = bundle.get("messageSignature")
    if not isinstance(msg_sig, dict):
        return False, "missing messageSignature"
    msg_digest = msg_sig.get("messageDigest")
    if not isinstance(msg_digest, dict):
        return False, "missing messageSignature.messageDigest"
    algo = msg_digest.get("algorithm")
    if algo not in ("SHA2_256", "SHA256"):
        return False, f"unsupported messageDigest algorithm {algo!r}"
    try:
        claimed_digest = base64.b64decode(msg_digest.get("digest", ""), validate=True)
        sig_bytes = base64.b64decode(msg_sig.get("signature", ""), validate=True)
    except (ValueError, TypeError) as exc:
        return False, f"invalid base64 in messageSignature: {exc}"
    if claimed_digest != actual_digest:
        return False, f"bundle messageDigest {claimed_digest.hex()} != blob sha256 {actual_digest.hex()}"
    if not sig_bytes:
        return False, "empty messageSignature.signature"

    vm = bundle.get("verificationMaterial")
    if not isinstance(vm, dict):
        return False, "missing verificationMaterial"
    cert_raw_b64: str | None = None
    cert_obj = vm.get("certificate")
    if isinstance(cert_obj, dict) and isinstance(cert_obj.get("rawBytes"), str):
        cert_raw_b64 = cert_obj["rawBytes"]
    else:
        chain = (vm.get("x509CertificateChain") or {}).get("certificates") or []
        if chain and isinstance(chain[0], dict) and isinstance(chain[0].get("rawBytes"), str):
            cert_raw_b64 = chain[0]["rawBytes"]
    if not cert_raw_b64:
        return False, "missing verificationMaterial signing certificate"
    try:
        cert_der = base64.b64decode(cert_raw_b64, validate=True)
    except ValueError as exc:
        return False, f"invalid certificate base64: {exc}"

    tlog_entries = vm.get("tlogEntries")
    if not isinstance(tlog_entries, list) or not tlog_entries:
        return False, "missing tlogEntries in verificationMaterial"
    if not any(
        isinstance(e, dict) and (e.get("inclusionProof") or e.get("inclusionPromise"))
        for e in tlog_entries
    ):
        return False, "tlogEntries lack inclusionProof/inclusionPromise"

    try:
        exts = parse_fulcio_extensions(cert_der)
    except (ValueError, UnicodeDecodeError) as exc:
        return False, f"invalid Fulcio certificate extensions: {exc}"

    base_server = server_url.rstrip("/")
    expected_repo_uri = f"{base_server}/{repo}"
    expected_ref = f"refs/tags/{tag}"
    expected_signer = f"{expected_repo_uri}/.github/workflows/release.yml@{expected_ref}"

    if exts.get(8) != FULCIO_ISSUER_EXPECTED:
        return False, f"unexpected Fulcio OIDC issuer v2 {exts.get(8)!r}"
    if exts.get(17) != expected_owner_id:
        return False, f"unexpected Fulcio source repository owner ID (.1.17) {exts.get(17)!r} != {expected_owner_id!r}"
    if exts.get(12) != expected_repo_uri:
        return False, f"unexpected Fulcio source repo URI {exts.get(12)!r} != {expected_repo_uri!r}"
    if exts.get(9) != expected_signer:
        return False, f"unexpected Fulcio build signer URI {exts.get(9)!r} != {expected_signer!r}"
    cert_sha = exts.get(13)
    if not isinstance(cert_sha, str) or not HEX40_RE.match(cert_sha) or cert_sha.lower() != expected_sha.lower():
        return False, f"unexpected Fulcio source repository digest (.1.13) {cert_sha!r} != {expected_sha.lower()!r}"
    if exts.get(14) != expected_ref:
        return False, f"unexpected Fulcio source ref {exts.get(14)!r} != {expected_ref!r}"
    if exts.get(11) != FULCIO_RUNNER_EXPECTED:
        return False, f"unexpected Fulcio runner environment {exts.get(11)!r}"

    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = pathlib.Path(tmp)
        cert_der_path = tmp_path / "cert.der"
        cert_pem_path = tmp_path / "cert.pem"
        pub_pem_path = tmp_path / "pub.pem"
        sig_path = tmp_path / "sig.bin"
        cert_der_path.write_bytes(cert_der)
        cert_pem_path.write_bytes(_der_to_pem(cert_der))
        sig_path.write_bytes(sig_bytes)

        pub_proc = subprocess.run(
            ["openssl", "x509", "-inform", "DER", "-in", str(cert_der_path), "-pubkey", "-noout"],
            capture_output=True,
            check=False,
        )
        if pub_proc.returncode != 0 or not pub_proc.stdout:
            return False, f"openssl x509 pubkey extraction failed: {pub_proc.stderr.decode('utf-8', errors='replace')}"
        pub_pem_path.write_bytes(pub_proc.stdout)

        if blob_bytes is not None:
            blob_path = tmp_path / "blob.bin"
            blob_path.write_bytes(blob_bytes)
            ver_proc = subprocess.run(
                [
                    "openssl",
                    "dgst",
                    "-sha256",
                    "-verify",
                    str(pub_pem_path),
                    "-signature",
                    str(sig_path),
                    str(blob_path),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
        else:
            dig_path = tmp_path / "digest.bin"
            dig_path.write_bytes(actual_digest)
            ver_proc = subprocess.run(
                [
                    "openssl",
                    "pkeyutl",
                    "-verify",
                    "-pubin",
                    "-inkey",
                    str(pub_pem_path),
                    "-in",
                    str(dig_path),
                    "-sigfile",
                    str(sig_path),
                    "-pkeyopt",
                    "digest:sha256",
                ],
                capture_output=True,
                text=True,
                check=False,
            )
        if ver_proc.returncode != 0:
            return False, f"leaf signature cryptographic verification failed: {ver_proc.stderr.strip() or ver_proc.stdout.strip()}"

        effective_ca = ca_bundle_path or os.environ.get("HYA_SIGSTORE_CA_BUNDLE") or ""
        if effective_ca:
            ca_proc = subprocess.run(
                ["openssl", "verify", "-no_check_time", "-CAfile", effective_ca, str(cert_pem_path)],
                capture_output=True,
                text=True,
                check=False,
            )
            if ca_proc.returncode != 0:
                return False, f"certificate chain verification failed: {ca_proc.stderr.strip() or ca_proc.stdout.strip()}"

        should_run_cosign = use_cosign
        if should_run_cosign is None:
            should_run_cosign = (
                blob_bytes is not None
                and os.environ.get("RELEASE_CI_SKIP_COSIGN_VERIFY") != "1"
                and shutil.which("cosign") is not None
            )
        if should_run_cosign:
            if blob_bytes is None:
                return False, "cosign verify-blob requires blob_bytes"
            bundle_path = tmp_path / "bundle.sigstore.json"
            bundle_path.write_bytes(bundle_bytes)
            cosign_proc = subprocess.run(
                [
                    "cosign",
                    "verify-blob",
                    "--bundle",
                    str(bundle_path),
                    "--certificate-identity",
                    expected_signer,
                    "--certificate-oidc-issuer",
                    FULCIO_ISSUER_EXPECTED,
                    str(tmp_path / "blob.bin"),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if cosign_proc.returncode != 0:
                return False, f"cosign verify-blob failed: {cosign_proc.stderr.strip() or cosign_proc.stdout.strip()}"

    return True, "ok"


def _download_release_asset(client: GitHubClient, asset: dict[str, Any]) -> bytes:
    api_url = asset.get("url")
    if api_url:
        return client.get(
            "",
            mode="bytes",
            full_url=api_url,
            accept="application/octet-stream",
            timeout=120,
        )
    aid = asset.get("id")
    if aid is not None:
        return client.get(
            f"releases/assets/{aid}",
            mode="bytes",
            accept="application/octet-stream",
            timeout=120,
        )
    dl_url = asset.get("browser_download_url")
    if dl_url:
        return client.get(
            "",
            mode="bytes",
            full_url=dl_url,
            accept="application/octet-stream",
            timeout=120,
        )
    raise ValueError(f"release asset {asset.get('name')!r} has no download URL or id")


def verify_existing_public_release(
    client: GitHubClient,
    release: dict[str, Any] | None,
    *,
    tag: str,
    expected_sha: str,
    version: str,
    abi_version: str,
    sdk_version: str,
    expected_owner_id: str | None = None,
    server_url: str = "https://github.com",
    ca_bundle_path: str | None = None,
    use_cosign: bool | None = None,
) -> tuple[bool, str]:
    """Self-contained cryptographic health check of an existing public release.

    Raises TagVerificationError if a public release exists but the live git tag
    was deleted or moved away from `expected_sha` (fail-closed).
    """
    if not release or release.get("draft") is not False:
        return False, "no public release exists"
    if release.get("tag_name") != tag:
        return False, f"public release tag_name {release.get('tag_name')!r} != {tag!r}"

    # (0) Resolve expected GitHub repository owner ID (.1.17) before verifying bundles.
    try:
        resolved_owner_id = (
            expected_owner_id
            if expected_owner_id is not None
            else resolve_expected_owner_id(client, client.repo)
        )
    except (RuntimeError, urllib.error.URLError) as exc:
        return False, f"failed to resolve expected repository owner ID: {exc}"

    # (1) Verify live git tag still peels to expected_sha (fail closed on retraction/movement).
    try:
        verify_live_tag_sha(client, tag, expected_sha)
    except (RuntimeError, urllib.error.URLError) as exc:
        if isinstance(exc, TagVerificationError):
            raise
        return False, f"failed to verify live git tag: {exc}"

    # (2) Verify exact 21 expected asset filenames exist with state == uploaded, size > 0,
    #     zero foreign/unexpected assets, and valid sha256:<hex> digests on all 14 non-signature assets.
    data_files, sig_pairs = expected_asset_groups(version, abi_version, sdk_version)
    sig_names = [s for s, _ in sig_pairs]
    expected_all = set(data_files) | set(sig_names)
    grouped = assets_by_name(release)
    extra_assets = sorted(set(grouped.keys()) - expected_all)
    if extra_assets:
        return False, f"unexpected foreign release asset(s): {extra_assets}"

    asset_digests: dict[str, str] = {}
    asset_objs: dict[str, dict[str, Any]] = {}
    for name in data_files:
        entries = grouped.get(name, [])
        if len(entries) != 1:
            return False, f"expected 1 asset for {name}, found {len(entries)}"
        a = entries[0]
        if a.get("state") != "uploaded" or (a.get("size") or 0) <= 0:
            return False, f"asset {name} not uploaded or empty"
        digest_str = a.get("digest") or ""
        m = SHA256_DIGEST_RE.match(digest_str)
        if not m:
            return False, f"asset {name} missing sha256 digest ({digest_str!r})"
        asset_digests[name] = m.group(1)
        asset_objs[name] = a

    for sig_name in sig_names:
        entries = grouped.get(sig_name, [])
        if len(entries) != 1:
            return False, f"expected 1 asset for {sig_name}, found {len(entries)}"
        a = entries[0]
        if a.get("state") != "uploaded" or (a.get("size") or 0) <= 0:
            return False, f"signature asset {sig_name} not uploaded or empty"
        asset_objs[sig_name] = a

    # (3) Download SHA256SUMS, ABI-SDK-SHA256SUMS, 3 standalone abi-manifest-<target>.json,
    #     3 SDKs, 3 kits, and 7 .sigstore.json bundles
    #     (skipping the large .tar.xz host archives, which are bound via asset["digest"]).
    signed_blobs = [target_name for _, target_name in sig_pairs]
    manifest_files = [f"abi-manifest-{t}.json" for t in TARGETS]
    verified_data_downloads = list(
        dict.fromkeys(["SHA256SUMS", "ABI-SDK-SHA256SUMS", *manifest_files, *signed_blobs])
    )
    download_names = list(dict.fromkeys([*verified_data_downloads, *sig_names]))
    downloaded: dict[str, bytes] = {}
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            futs = {
                name: pool.submit(_download_release_asset, client, asset_objs[name])
                for name in download_names
            }
            for name, fut in futs.items():
                downloaded[name] = fut.result()
    except (RuntimeError, urllib.error.URLError, ValueError, OSError) as exc:
        return False, f"failed to download release assets for verification: {exc}"

    for name in verified_data_downloads:
        raw = downloaded[name]
        if len(raw) != asset_objs[name].get("size"):
            return False, f"downloaded {name} size {len(raw)} != release asset size {asset_objs[name].get('size')}"
        actual_hex = hashlib.sha256(raw).hexdigest()
        if actual_hex != asset_digests[name]:
            return False, f"downloaded {name} sha256 {actual_hex} != release digest {asset_digests[name]}"

    expected_sha_entries: list[str] = []
    expected_abi_entries: list[str] = []
    for t in TARGETS:
        archive = f"hya-{version}-{t}.tar.xz"
        kit = f"hya-abi-v3-kit-{abi_version}-{t}.tar.gz"
        sdk = f"hya-abi-v3-sdk-{sdk_version}-{t}.tar.gz"
        manifest = f"abi-manifest-{t}.json"
        expected_sha_entries.extend([f"./{archive}", f"./{kit}"])
        expected_abi_entries.extend([f"./{sdk}", f"./{kit}", f"./{manifest}"])

    try:
        sha_map, _ = parse_checksum_text(downloaded["SHA256SUMS"].decode("utf-8"), "SHA256SUMS", expected_sha_entries)
        abi_map, _ = parse_checksum_text(
            downloaded["ABI-SDK-SHA256SUMS"].decode("utf-8"), "ABI-SDK-SHA256SUMS", expected_abi_entries
        )
    except (UnicodeDecodeError, ValueError) as exc:
        return False, f"checksum manifest validation failed: {exc}"

    for rel_name, listed_hex in list(sha_map.items()) + list(abi_map.items()):
        fname = rel_name[2:] if rel_name.startswith("./") else rel_name
        if asset_digests.get(fname) != listed_hex:
            return False, f"manifest entry {fname} ({listed_hex}) != release asset digest ({asset_digests.get(fname)})"

    # (4) Cryptographically verify all 7 .sigstore.json bundles against the release's own blob bytes.
    will_use_cosign = (
        use_cosign is True
        or (
            use_cosign is None
            and os.environ.get("RELEASE_CI_SKIP_COSIGN_VERIFY") != "1"
            and shutil.which("cosign") is not None
        )
    )
    if will_use_cosign:
        # Warm ~/.sigstore TUF root once before 7-way parallel cosign verify-blob calls.
        init_proc = subprocess.run(["cosign", "initialize"], capture_output=True, text=True, check=False)
        if init_proc.returncode != 0:
            return False, f"cosign initialize failed: {init_proc.stderr.strip() or init_proc.stdout.strip()}"

    def _verify_one(pair: tuple[str, str]) -> tuple[str, bool, str]:
        sig_name, target_name = pair
        ok, reason = verify_sigstore_bundle(
            downloaded[sig_name],
            repo=client.repo,
            tag=tag,
            expected_sha=expected_sha,
            expected_owner_id=resolved_owner_id,
            blob_bytes=downloaded[target_name],
            expected_digest_hex=asset_digests[target_name],
            server_url=server_url,
            ca_bundle_path=ca_bundle_path,
            use_cosign=use_cosign,
        )
        return sig_name, ok, reason

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(sig_pairs)) as pool:
        for sig_name, ok, reason in pool.map(_verify_one, sig_pairs):
            if not ok:
                return False, f"{sig_name} verification failed: {reason}"

    # (5) Verify standalone abi-manifest-<target>.json contents and correspondence with signed SDKs.
    for t in TARGETS:
        manifest_name = f"abi-manifest-{t}.json"
        sdk_name = f"hya-abi-v3-sdk-{sdk_version}-{t}.tar.gz"
        ok, reason = verify_target_abi_manifests(
            target=t,
            standalone_bytes=downloaded[manifest_name],
            sdk_tar_gz_bytes=downloaded[sdk_name],
            version=version,
            abi_version=abi_version,
            sdk_version=sdk_version,
        )
        if not ok:
            return False, reason

    return True, "ok"


# ---------------------------------------------------------------------------
# Finding 3: Shared Donor Filtering & Independent PR Base SHA Binding
# ---------------------------------------------------------------------------


def pr_base_matches_main_repo(pr: dict[str, Any], repo: str) -> bool:
    base = pr.get("base") or {}
    if base.get("ref") != "main":
        return False
    base_repo = base.get("repo") or {}
    full_name = base_repo.get("full_name")
    if full_name is not None:
        return full_name == repo
    repo_url = (base_repo.get("url") or "").rstrip("/")
    return bool(repo_url) and repo_url.endswith(f"/repos/{repo}")


def resolve_authoritative_pr_base_sha(run: dict[str, Any], repo: str) -> str | None:
    """Return the single unambiguous authoritative PR base.sha from `run['pull_requests']`.

    Never falls back to `/commits/<head_sha>/pulls`; empty or ambiguous `run['pull_requests']`
    returns `None` (clean donor miss).
    """
    head_sha = run.get("head_sha") or ""
    if not HEX40_RE.match(head_sha):
        return None

    prs = run.get("pull_requests")
    if not isinstance(prs, list) or not prs:
        return None

    matching_base_shas: list[str] = []
    for pr in prs:
        if not isinstance(pr, dict) or not pr_base_matches_main_repo(pr, repo):
            continue
        pr_head_sha = (pr.get("head") or {}).get("sha")
        if pr_head_sha:
            if pr_head_sha != head_sha:
                continue
        base_sha = (pr.get("base") or {}).get("sha")
        if not isinstance(base_sha, str) or not HEX40_RE.match(base_sha):
            return None
        matching_base_shas.append(base_sha.lower())

    if len(matching_base_shas) != 1:
        return None
    return matching_base_shas[0]


def is_allowed_donor_run(run: dict[str, Any], repo: str, current_run_id: int) -> bool:
    if run.get("id") == current_run_id:
        return False
    if (run.get("head_repository") or {}).get("full_name") != repo:
        return False
    event = run.get("event")
    head_branch = run.get("head_branch") or ""
    if event in ("push", "schedule", "workflow_dispatch"):
        return head_branch == "main"
    if event == "pull_request":
        if not head_branch or TAG_BRANCH_RE.match(head_branch):
            return False
        return resolve_authoritative_pr_base_sha(run, repo) is not None
    return False


class DonorMetadataCache:
    """Per-run cache for donor tree SHAs, ancestry, and recipe digests."""

    def __init__(
        self,
        client: GitHubClient,
        *,
        anchor_sha: str,
        anchor_tree_sha: str,
        anchor_wf_sha256: str,
        anchor_script_sha256: str,
    ) -> None:
        self.client = client
        self.tree_cache: dict[str, str | None] = {anchor_sha: anchor_tree_sha}
        self.wf_sha256_cache: dict[str, str | None] = {anchor_sha: anchor_wf_sha256}
        self.script_sha256_cache: dict[str, str | None] = {anchor_sha: anchor_script_sha256}
        self.base_on_main_cache: dict[str, bool] = {}

    def populate_trees(self, shas: list[str | None]) -> None:
        unknown = [s for s in dict.fromkeys(shas) if s and s not in self.tree_cache]
        if not unknown:
            return

        def fetch_tree(s: str) -> tuple[str, str | None]:
            data = self.client.get(f"commits/{s}", optional=True)
            return s, (data or {}).get("commit", {}).get("tree", {}).get("sha")

        with concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
            for s, t in pool.map(fetch_tree, unknown):
                self.tree_cache[s] = t

    def is_commit_on_main(self, ref_sha: str) -> bool:
        if ref_sha not in self.base_on_main_cache:
            cmp_data = self.client.get(f"compare/{ref_sha}...main?per_page=1", optional=True)
            self.base_on_main_cache[ref_sha] = bool(
                cmp_data and cmp_data.get("status") in ("identical", "ahead")
            )
        return self.base_on_main_cache[ref_sha]

    def workflow_sha256_at_ref(self, ref_sha: str) -> str | None:
        if ref_sha not in self.wf_sha256_cache:
            raw = self.client.get(
                f"contents/.github/workflows/release.yml?ref={ref_sha}",
                mode="bytes",
                optional=True,
            )
            self.wf_sha256_cache[ref_sha] = hashlib.sha256(raw).hexdigest() if raw is not None else None
        return self.wf_sha256_cache[ref_sha]

    def script_sha256_at_ref(self, ref_sha: str) -> str | None:
        if ref_sha not in self.script_sha256_cache:
            raw = self.client.get(
                f"contents/.github/scripts/release_ci.py?ref={ref_sha}",
                mode="bytes",
                optional=True,
            )
            self.script_sha256_cache[ref_sha] = hashlib.sha256(raw).hexdigest() if raw is not None else None
        return self.script_sha256_cache[ref_sha]


def verify_provenance_records(
    provs: list[tuple[str, Any]],
    *,
    run: dict[str, Any],
    expected_tree_sha: str,
    expected_wf_sha256: str,
    expected_script_sha256: str,
    cache: DonorMetadataCache,
) -> tuple[bool, str]:
    event = run.get("event")
    auth_base_sha: str | None = None
    if event == "pull_request":
        auth_base_sha = resolve_authoritative_pr_base_sha(run, cache.client.repo)
        if not auth_base_sha:
            return (
                False,
                f"pull_request donor run {run.get('id')} lacks an unambiguous run.pull_requests base.sha on main",
            )

    for target, prov in provs:
        if not isinstance(prov, dict):
            return False, f"build-provenance-{target}.json is not a JSON object"
        if prov.get("target") != target:
            return False, f"build-provenance-{target}.json target mismatch {prov.get('target')!r}"
        if prov.get("source_tree_sha") != expected_tree_sha:
            return False, f"build-provenance-{target}.json source_tree_sha mismatch"
        if prov.get("release_workflow_sha256") != expected_wf_sha256:
            return False, f"build-provenance-{target}.json release_workflow_sha256 mismatch"
        if prov.get("release_script_sha256") != expected_script_sha256:
            return False, f"build-provenance-{target}.json release_script_sha256 mismatch"
        if prov.get("event_name") != event:
            return False, f"build-provenance-{target}.json event_name {prov.get('event_name')!r} != {event!r}"
        if event == "pull_request":
            pr_base_sha = prov.get("pr_base_sha")
            if not isinstance(pr_base_sha, str) or not HEX40_RE.match(pr_base_sha):
                return False, f"build-provenance-{target}.json invalid pr_base_sha {pr_base_sha!r}"
            assert auth_base_sha is not None
            if pr_base_sha.lower() != auth_base_sha:
                return (
                    False,
                    f"build-provenance-{target}.json pr_base_sha {pr_base_sha[:12]} != authoritative run.pull_requests base.sha {auth_base_sha[:12]}",
                )
            if not cache.is_commit_on_main(pr_base_sha):
                return False, f"pull_request base {pr_base_sha[:12]} is not on main"
            if cache.workflow_sha256_at_ref(pr_base_sha) != expected_wf_sha256:
                return False, f"pull_request base {pr_base_sha[:12]} release.yml sha256 mismatch"
            if cache.script_sha256_at_ref(pr_base_sha) != expected_script_sha256:
                return False, f"pull_request base {pr_base_sha[:12]} release_ci.py sha256 mismatch"
    return True, "ok"


def donor_artifacts_for_run(client: GitHubClient, run_id: int) -> dict[str, str] | None:
    data = client.get(f"actions/runs/{run_id}/artifacts?per_page=30", optional=True)
    if not data:
        return None
    found: dict[str, str] = {}
    for art in data.get("artifacts", []):
        name = art.get("name")
        url = art.get("archive_download_url")
        if name in REQUIRED_ARTIFACTS and url and not art.get("expired", False):
            found[name] = url
    if len(found) == len(REQUIRED_ARTIFACTS):
        return found
    return None


def safe_extract_zip(zip_bytes: bytes, dest_dir: str) -> None:
    dest_real = os.path.realpath(dest_dir)
    with zipfile.ZipFile(io.BytesIO(zip_bytes)) as zf:
        for info in zf.infolist():
            if info.is_dir():
                continue
            target_path = os.path.realpath(os.path.join(dest_real, info.filename))
            if not (target_path == dest_real or target_path.startswith(dest_real + os.sep)):
                raise ValueError(f"unsafe zip path {info.filename!r}")
            os.makedirs(os.path.dirname(target_path), exist_ok=True)
            with zf.open(info, "r") as src, open(target_path, "wb") as dst:
                shutil.copyfileobj(src, dst)


# ---------------------------------------------------------------------------
# Subcommand: validate (fast-release Step 1)
# ---------------------------------------------------------------------------


def paginate_github_list(client: GitHubClient, path_base: str, key: str) -> list[dict[str, Any]]:
    """Paginate a GitHub REST collection endpoint (`per_page=100&page=1..N`) until exhausted."""
    items: list[dict[str, Any]] = []
    page = 1
    sep = "&" if "?" in path_base else "?"
    while True:
        data = client.get(f"{path_base}{sep}per_page=100&page={page}")
        batch = (data or {}).get(key, []) if isinstance(data, dict) else []
        items.extend(batch)
        if len(batch) < 100:
            return items
        page += 1


def _parse_iso_ts(val: Any) -> float:
    """Parse an ISO-8601 timestamp string into a UTC epoch float (0.0 if missing/invalid)."""
    if not isinstance(val, str) or not val.strip():
        return 0.0
    norm = re.sub(r"\.(\d+)", lambda m: "." + (m.group(1) + "000000")[:6], val.strip())
    if norm.endswith("Z"):
        norm = norm[:-1] + "+00:00"
    try:
        dt = datetime.datetime.fromisoformat(norm)
    except ValueError:
        return 0.0
    if dt.tzinfo is None:
        dt = dt.replace(tzinfo=datetime.timezone.utc)
    return dt.timestamp()


def validate_tag_on_main_and_ci_gate(
    client: GitHubClient,
    *,
    tag: str,
    sha: str,
    server_url: str = "https://github.com",
    compare_data: dict[str, Any] | None = None,
    push_runs_list: list[dict[str, Any]] | None = None,
    dispatch_runs_list: list[dict[str, Any]] | None = None,
    check_runs_list: list[dict[str, Any]] | None = None,
) -> int:
    """Verify `tag` commit `sha` is on `main` and admitted by canonical `ci.yml` + `ci-gate`.

    Uses server-side `event=push` and `event=workflow_dispatch` filtering with full pagination
    (plus paginated `check-runs` and `jobs`) and enforces per-job latest-non-skipped convergence
    plus baseline scope coverage (`push` or full-scope `workflow_dispatch`).
    """
    if (
        compare_data is None
        or push_runs_list is None
        or dispatch_runs_list is None
        or check_runs_list is None
    ):
        with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
            f_cmp = (
                pool.submit(client.get, f"compare/{sha}...main?per_page=1")
                if compare_data is None
                else None
            )
            f_push = (
                pool.submit(
                    paginate_github_list,
                    client,
                    f"actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed",
                    "workflow_runs",
                )
                if push_runs_list is None
                else None
            )
            f_disp = (
                pool.submit(
                    paginate_github_list,
                    client,
                    f"actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed",
                    "workflow_runs",
                )
                if dispatch_runs_list is None
                else None
            )
            f_chk = (
                pool.submit(
                    paginate_github_list,
                    client,
                    f"commits/{sha}/check-runs?check_name=ci-gate&status=completed",
                    "check_runs",
                )
                if check_runs_list is None
                else None
            )
            if f_cmp is not None:
                compare_data = f_cmp.result()
            if f_push is not None:
                push_runs_list = f_push.result()
            if f_disp is not None:
                dispatch_runs_list = f_disp.result()
            if f_chk is not None:
                check_runs_list = f_chk.result()

    assert compare_data is not None
    assert push_runs_list is not None
    assert dispatch_runs_list is not None
    assert check_runs_list is not None

    status = compare_data.get("status")
    if status not in ("identical", "ahead"):
        raise SystemExit(
            f"release tag '{tag}' points at {sha}, which is not on main (compare status: {status})"
        )

    seen_runs: dict[int, dict[str, Any]] = {}
    for r in push_runs_list + dispatch_runs_list:
        rid = r.get("id")
        if (
            isinstance(rid, int)
            and (r.get("head_repository") or {}).get("full_name") == client.repo
            and r.get("head_sha") == sha
            and r.get("status") == "completed"
            and r.get("event") in ("push", "workflow_dispatch")
        ):
            seen_runs[rid] = r

    if not seen_runs:
        raise SystemExit(
            f"release tag '{tag}': no completed canonical ci.yml push/workflow_dispatch run found on {sha}"
        )

    run_ids = list(seen_runs.keys())
    jobs_by_run: dict[int, list[dict[str, Any]]] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(8, len(run_ids))) as pool:
        futs = {
            rid: pool.submit(paginate_github_list, client, f"actions/runs/{rid}/jobs", "jobs")
            for rid in run_ids
        }
        for rid, fut in futs.items():
            jobs_by_run[rid] = fut.result()

    attempt_ts_by_run: dict[int, float] = {}
    for rid, r in seen_runs.items():
        job_ts = [
            _parse_iso_ts(j.get("completed_at") or j.get("started_at"))
            for j in jobs_by_run.get(rid, [])
            if isinstance(j, dict)
        ]
        max_job_ts = max(job_ts) if job_ts else 0.0
        attempt_ts_by_run[rid] = (
            max_job_ts if max_job_ts > 0.0 else _parse_iso_ts(r.get("updated_at") or r.get("created_at"))
        )

    ci_runs = sorted(
        seen_runs.values(),
        key=lambda r: (attempt_ts_by_run[r["id"]], int(r.get("run_attempt") or 1), int(r.get("id") or 0)),
    )

    latest_ci_run = ci_runs[-1]
    latest_ci_run_id = latest_ci_run["id"]
    if latest_ci_run.get("conclusion") != "success":
        raise SystemExit(
            f"release tag '{tag}': latest canonical ci.yml run {latest_ci_run_id} on {sha} "
            f"concluded with '{latest_ci_run.get('conclusion')}' (expected 'success')"
        )

    expected_prefix = f"{server_url.rstrip('/')}/{client.repo}/actions/runs/{latest_ci_run_id}/"
    if not any(
        r.get("name") == "ci-gate"
        and (r.get("app") or {}).get("slug") == "github-actions"
        and r.get("status") == "completed"
        and r.get("conclusion") == "success"
        and (r.get("details_url") or "").startswith(expected_prefix)
        for r in check_runs_list
    ):
        raise SystemExit(
            f"release tag '{tag}': no green github-actions ci-gate check-run bound to "
            f"latest canonical ci.yml run {latest_ci_run_id} on {sha}"
        )

    if not jobs_by_run.get(latest_ci_run_id):
        raise SystemExit(f"release tag '{tag}': canonical ci.yml run {latest_ci_run_id} has no job records")

    run_eff_jobs: dict[int, dict[str, Any]] = {}
    run_pty_ok: dict[int, bool] = {}
    for r in ci_runs:
        rid = r["id"]
        jm: dict[str, Any] = {}
        bb_steps: dict[str, Any] = {}
        for j in jobs_by_run.get(rid, []):
            jname = j.get("name")
            jconc = j.get("conclusion")
            if not jname:
                continue
            if rid == latest_ci_run_id and jconc not in ("success", "skipped"):
                raise SystemExit(
                    f"release tag '{tag}': job '{jname}' in admitting ci.yml run {latest_ci_run_id} "
                    f"concluded '{jconc}'"
                )
            prev = jm.get(jname)
            if (
                prev is None
                or (prev == "skipped" and jconc != "skipped")
                or (prev == "success" and jconc not in ("success", "skipped"))
            ):
                jm[jname] = jconc
            if jname == "build-bin":
                for st in j.get("steps") or []:
                    if isinstance(st, dict) and st.get("name"):
                        bb_steps[st["name"]] = st.get("conclusion")

        eff: dict[str, Any] = {k: v for k, v in jm.items() if k != "build-bin"}
        bb_conc = jm.get("build-bin")
        dl_conc = jm.get("darwin-lint")
        pty_ok = False
        if bb_conc is not None and bb_conc != "skipped":
            if dl_conc == "skipped":
                eff["build-bin(frontend-only)"] = bb_conc
            elif bb_conc == "success":
                if dl_conc is not None and (not bb_steps or bb_steps.get(CI_RUST_TESTS_STEP) == "success"):
                    eff["build-bin(rust)"] = "success"
                    pty_ok = (
                        dl_conc == "success"
                        and bb_steps.get(CI_PTY_INSTALL_STEP) == "success"
                        and bb_steps.get(CI_PTY_PARITY_STEP) == "success"
                    )
                else:
                    eff["build-bin(frontend-only)"] = "success"
            else:
                eff["build-bin(rust)"] = bb_conc
        run_eff_jobs[rid] = eff
        run_pty_ok[rid] = pty_ok

    if run_eff_jobs[latest_ci_run_id].get("ci-gate") != "success":
        raise SystemExit(
            f"release tag '{tag}': admitting ci.yml run {latest_ci_run_id} missing passing ci-gate job"
        )

    has_baseline = any(
        (
            r.get("event") == "push"
            and run_eff_jobs[r["id"]].get("changes") == "success"
            and run_eff_jobs[r["id"]].get("ci-gate") in ("success", "failure")
        )
        or (
            r.get("event") == "workflow_dispatch"
            and run_eff_jobs[r["id"]].get("ci-gate") in ("success", "failure")
            and all(run_eff_jobs[r["id"]].get(n) not in (None, "skipped") for n in REQUIRED_FULL_DISPATCH_JOBS)
        )
        for r in ci_runs
    )
    if not has_baseline:
        raise SystemExit(
            f"release tag '{tag}': no push or full-scope workflow_dispatch ci.yml baseline run on {sha}"
        )

    latest_non_skipped: dict[str, tuple[int, int, Any]] = {}
    for idx, r in enumerate(ci_runs):
        rid = r["id"]
        for jname, jconc in run_eff_jobs[rid].items():
            if jconc != "skipped":
                latest_non_skipped[jname] = (idx, rid, jconc)

    for jname, (idx, rid, jconc) in sorted(latest_non_skipped.items()):
        if jconc == "success":
            continue
        # Standalone `tui` runs only when `rust=false`; a newer `build-bin(rust)` run ONLY
        # supersedes it when co-located PTY steps actually ran and succeeded.
        if jname == "tui" and any(run_pty_ok[ci_runs[k]["id"]] for k in range(idx + 1, len(ci_runs))):
            continue
        # Full `build-bin(rust)` is a strict superset of `build-bin(frontend-only)`.
        if jname == "build-bin(frontend-only)" and any(
            run_eff_jobs[ci_runs[k]["id"]].get("build-bin(rust)") == "success"
            for k in range(idx + 1, len(ci_runs))
        ):
            continue
        raise SystemExit(
            f"release tag '{tag}': job '{jname}' last non-skipped run {rid} on {sha} "
            f"concluded '{jconc}' (expected 'success')"
        )

    return latest_ci_run_id


def cmd_validate(_args: argparse.Namespace) -> int:
    tag = os.environ["GITHUB_REF_NAME"]
    m = TAG_RE.match(tag)
    if not m:
        raise SystemExit(f"release tag '{tag}' must match vx.x.x[-suffix]")
    version = m.group(1)

    client = client_from_env()
    sha = os.environ["GITHUB_SHA"]
    server_url = os.environ.get("GITHUB_SERVER_URL", "https://github.com").rstrip("/")

    compare_path = f"compare/{sha}...main?per_page=1"
    push_runs_base = f"actions/workflows/ci.yml/runs?head_sha={sha}&event=push&status=completed"
    dispatch_runs_base = f"actions/workflows/ci.yml/runs?head_sha={sha}&event=workflow_dispatch&status=completed"
    checks_base = f"commits/{sha}/check-runs?check_name=ci-gate&status=completed"

    requests_map = {
        "compare": (compare_path, "json"),
        "commit": (f"commits/{sha}", "json"),
        "versions": (f"contents/versions.toml?ref={sha}", "text"),
        "root_cargo": (f"contents/Cargo.toml?ref={sha}", "text"),
        "backend_cargo": (f"contents/crates/hya-backend/Cargo.toml?ref={sha}", "text"),
        "sdk_cargo": (f"contents/crates/hya-bundle-sdk/Cargo.toml?ref={sha}", "text"),
        "frontend": (f"contents/packages/hya-tui/frontend-version.ts?ref={sha}", "text"),
        "changelog": (f"contents/CHANGELOG.md?ref={sha}", "text"),
        "workflow": (f"contents/.github/workflows/release.yml?ref={sha}", "bytes"),
        "script": (f"contents/.github/scripts/release_ci.py?ref={sha}", "bytes"),
    }
    results: dict[str, Any] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=13) as pool:
        futs: dict[str, concurrent.futures.Future[Any]] = {
            k: pool.submit(client.get, p, mode=mode) for k, (p, mode) in requests_map.items()
        }
        futs["push_runs"] = pool.submit(paginate_github_list, client, push_runs_base, "workflow_runs")
        futs["dispatch_runs"] = pool.submit(paginate_github_list, client, dispatch_runs_base, "workflow_runs")
        futs["checks"] = pool.submit(paginate_github_list, client, checks_base, "check_runs")
        for k, fut in futs.items():
            try:
                results[k] = fut.result()
            except RuntimeError as exc:
                raise SystemExit(str(exc))

    latest_ci_run_id = validate_tag_on_main_and_ci_gate(
        client,
        tag=tag,
        sha=sha,
        server_url=server_url,
        compare_data=results["compare"],
        push_runs_list=results["push_runs"],
        dispatch_runs_list=results["dispatch_runs"],
        check_runs_list=results["checks"],
    )

    cargo_version = resolve_crate_version(results["root_cargo"], results["backend_cargo"])
    sdk_version = resolve_crate_version(results["root_cargo"], results["sdk_cargo"])
    manifest_version = parse_toml_section_value(results["versions"], None, "version")
    abi_version = parse_toml_section_value(results["versions"], None, "abi_version")
    minimum_backend = parse_toml_section_value(results["versions"], None, "minimum_backend_version")
    fe_ver_m = re.search(r'export const frontendVersion\s*=\s*"([^"]+)"', results["frontend"])
    fe_min_m = re.search(r'export const minimumBackendVersion\s*=\s*"([^"]+)"', results["frontend"])
    frontend_version = fe_ver_m.group(1) if fe_ver_m else None
    frontend_minimum = fe_min_m.group(1) if fe_min_m else None

    if cargo_version != version:
        raise SystemExit(f"hya-backend Cargo version '{cargo_version}' != tag version '{version}'")
    if manifest_version != version:
        raise SystemExit(f"versions.toml version '{manifest_version}' != tag version '{version}'")
    if frontend_version != version:
        raise SystemExit(f"frontend-version.ts frontendVersion '{frontend_version}' != tag version '{version}'")
    if not abi_version:
        raise SystemExit("versions.toml abi_version is missing")
    if not sdk_version:
        raise SystemExit("crates/hya-bundle-sdk/Cargo.toml package version is missing")
    if not minimum_backend or frontend_minimum != minimum_backend:
        raise SystemExit(
            f"minimum_backend_version mismatch: versions.toml='{minimum_backend}' vs frontend='{frontend_minimum}'"
        )
    if semver_core(version) < semver_core(minimum_backend):
        raise SystemExit(f"version '{version}' < minimum_backend_version '{minimum_backend}'")

    changelog = results["changelog"]
    if not changelog.strip():
        raise SystemExit("CHANGELOG.md is empty")
    first_heading = next((line for line in changelog.splitlines() if line.startswith("# ")), "")
    if first_heading != f"# {version}":
        raise SystemExit(f"CHANGELOG.md top heading '{first_heading}' != '# {version}'")

    with open("RELEASE_NOTES.md", "w", encoding="utf-8") as fh:
        fh.write(render_release_notes(changelog, version))

    tag_tree_sha = results["commit"]["commit"]["tree"]["sha"]
    tag_workflow_sha256 = hashlib.sha256(results["workflow"]).hexdigest()
    tag_script_sha256 = hashlib.sha256(results["script"]).hexdigest()
    with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as fh:
        fh.write(f"VERSION={version}\n")
        fh.write(f"ABI_VERSION={abi_version}\n")
        fh.write(f"SDK_VERSION={sdk_version}\n")
        fh.write(f"TAG_TREE_SHA={tag_tree_sha}\n")
        fh.write(f"TAG_WORKFLOW_SHA256={tag_workflow_sha256}\n")
        fh.write(f"TAG_SCRIPT_SHA256={tag_script_sha256}\n")
    print(
        f"Validated {tag} (commit={sha[:12]}, tree={tag_tree_sha[:12]}, "
        f"abi={abi_version}, sdk={sdk_version}, ci_run={latest_ci_run_id})"
    )
    return 0


# ---------------------------------------------------------------------------
# Subcommand: check-existing (O(1) health check for existing public release)
# ---------------------------------------------------------------------------


def _extract_bundle_claimed_digest_hex(bundle_bytes: bytes) -> str | None:
    try:
        bundle = json.loads(bundle_bytes.decode("utf-8"))
        digest_b64 = ((bundle.get("messageSignature") or {}).get("messageDigest") or {}).get("digest")
        if not isinstance(digest_b64, str) or not digest_b64:
            return None
        raw = base64.b64decode(digest_b64, validate=True)
        return raw.hex() if len(raw) == 32 else None
    except (UnicodeDecodeError, json.JSONDecodeError, ValueError, TypeError, AttributeError):
        return None


def classify_existing_release(
    client: GitHubClient,
    existing: dict[str, Any] | None,
    *,
    tag: str,
    expected_sha: str,
    version: str,
    abi_version: str,
    sdk_version: str,
    server_url: str = "https://github.com",
    expected_owner_id: str | None = None,
    ca_bundle_path: str | None = None,
    use_cosign: bool | None = None,
) -> tuple[str, str]:
    """Classify an existing release lookup into NOT_FOUND, HEALTHY, INCOMPLETE_ADDITIVE, or UNHEALTHY.

    - NOT_FOUND: no release exists (404) or only an unpublished draft (`draft == True`) exists.
    - HEALTHY: existing public (`draft == False`) release passes live peeled tag check,
      exact 21 assets (0 foreign), manifest digests, ABI lifecycle reconstruction, and all 7
      Sigstore bundle verifications (.1.13 + .1.17).
    - INCOMPLETE_ADDITIVE: existing public (`draft == False`) release passes live peeled tag check,
      has `< 21` assets that are strictly a non-empty subset of the 21 expected assets (0 foreign,
      0 duplicates, all uploaded & non-empty, >= 1 valid Sigstore bundle present), and every
      already-present Sigstore bundle verifies for `(repo, tag, expected_sha, expected_owner_id)`.
      `cmd_publish` will further verify every present asset against verified `dist/` before
      additively uploading only the missing files (0 DELETEs).
    - UNHEALTHY: existing public (`draft == False`) release failed any verification check
      or encountered an indeterminate HTTP/cosign/tag error (MUST fail closed with 0 mutations).
    """
    if existing is None or existing.get("draft") is True:
        return "NOT_FOUND", "no published release exists"
    if existing.get("draft") is not False:
        return "UNHEALTHY", f"indeterminate draft state {existing.get('draft')!r}"
    if existing.get("tag_name") != tag:
        return "UNHEALTHY", f"public release tag_name {existing.get('tag_name')!r} != {tag!r}"

    try:
        resolved_owner_id = (
            expected_owner_id
            if expected_owner_id is not None
            else resolve_expected_owner_id(client, client.repo)
        )
        verify_live_tag_sha(client, tag, expected_sha)
    except (TagVerificationError, RuntimeError, urllib.error.URLError) as exc:
        return "UNHEALTHY", str(exc)

    data_files, sig_pairs = expected_asset_groups(version, abi_version, sdk_version)
    sig_names = [s for s, _ in sig_pairs]
    expected_all = set(data_files) | set(sig_names)
    grouped = assets_by_name(existing)

    extra_assets = sorted(set(grouped.keys()) - expected_all)
    if extra_assets:
        return "UNHEALTHY", f"unexpected foreign release asset(s): {extra_assets}"

    if set(grouped.keys()) == expected_all:
        try:
            healthy, reason = verify_existing_public_release(
                client,
                existing,
                tag=tag,
                expected_sha=expected_sha,
                version=version,
                abi_version=abi_version,
                sdk_version=sdk_version,
                expected_owner_id=resolved_owner_id,
                server_url=server_url,
                ca_bundle_path=ca_bundle_path,
                use_cosign=use_cosign,
            )
        except (TagVerificationError, RuntimeError, urllib.error.URLError) as exc:
            return "UNHEALTHY", str(exc)
        if healthy:
            return "HEALTHY", "ok"
        return "UNHEALTHY", reason

    # Partial public release (< 21 assets): only classify as INCOMPLETE_ADDITIVE if strictly an
    # interrupted CI additive upload with >= 1 valid Sigstore bundle and zero corrupt/conflicting assets.
    present_sigs = [s for s in sig_names if s in grouped]
    if not present_sigs:
        return "UNHEALTHY", f"incomplete public release ({len(grouped)}/21 assets) has no Sigstore signature assets"

    asset_objs: dict[str, dict[str, Any]] = {}
    asset_digests: dict[str, str] = {}
    data_set = set(data_files)
    for name, entries in grouped.items():
        if len(entries) != 1:
            return "UNHEALTHY", f"expected 1 asset for {name}, found {len(entries)}"
        a = entries[0]
        if a.get("state") != "uploaded" or (a.get("size") or 0) <= 0:
            return "UNHEALTHY", f"asset {name} not uploaded or empty"
        if name in data_set:
            m = SHA256_DIGEST_RE.match(a.get("digest") or "")
            if not m:
                return "UNHEALTHY", f"asset {name} missing sha256 digest ({a.get('digest')!r})"
            asset_digests[name] = m.group(1)
        asset_objs[name] = a

    present_sig_pairs = [(s, t) for s, t in sig_pairs if s in grouped]
    download_names = list(
        dict.fromkeys(
            [s for s, _ in present_sig_pairs]
            + [t for _, t in present_sig_pairs if t in grouped]
        )
    )
    downloaded: dict[str, bytes] = {}
    try:
        with concurrent.futures.ThreadPoolExecutor(max_workers=min(8, len(download_names))) as pool:
            futs = {
                name: pool.submit(_download_release_asset, client, asset_objs[name])
                for name in download_names
            }
            for name, fut in futs.items():
                downloaded[name] = fut.result()
    except (RuntimeError, urllib.error.URLError, ValueError, OSError) as exc:
        return "UNHEALTHY", f"failed to download partial release assets for verification: {exc}"

    will_use_cosign = (
        use_cosign is True
        or (
            use_cosign is None
            and os.environ.get("RELEASE_CI_SKIP_COSIGN_VERIFY") != "1"
            and shutil.which("cosign") is not None
        )
    )
    if will_use_cosign and any(t in grouped for _, t in present_sig_pairs):
        init_proc = subprocess.run(["cosign", "initialize"], capture_output=True, text=True, check=False)
        if init_proc.returncode != 0:
            return "UNHEALTHY", f"cosign initialize failed: {init_proc.stderr.strip() or init_proc.stdout.strip()}"

    for sig_name, target_name in present_sig_pairs:
        if target_name in grouped:
            raw_target = downloaded[target_name]
            if len(raw_target) != asset_objs[target_name].get("size"):
                return "UNHEALTHY", f"downloaded {target_name} size mismatch on partial release"
            actual_hex = hashlib.sha256(raw_target).hexdigest()
            if actual_hex != asset_digests[target_name]:
                return "UNHEALTHY", f"downloaded {target_name} digest mismatch on partial release"
            ok, reason = verify_sigstore_bundle(
                downloaded[sig_name],
                repo=client.repo,
                tag=tag,
                expected_sha=expected_sha,
                expected_owner_id=resolved_owner_id,
                blob_bytes=raw_target,
                expected_digest_hex=asset_digests[target_name],
                server_url=server_url,
                ca_bundle_path=ca_bundle_path,
                use_cosign=use_cosign,
            )
        else:
            claimed_hex = _extract_bundle_claimed_digest_hex(downloaded[sig_name])
            if not claimed_hex:
                return "UNHEALTHY", f"{sig_name} missing valid messageDigest on partial release"
            ok, reason = verify_sigstore_bundle(
                downloaded[sig_name],
                repo=client.repo,
                tag=tag,
                expected_sha=expected_sha,
                expected_owner_id=resolved_owner_id,
                blob_bytes=None,
                expected_digest_hex=claimed_hex,
                server_url=server_url,
                ca_bundle_path=ca_bundle_path,
                use_cosign=False,
            )
        if not ok:
            return "UNHEALTHY", f"{sig_name} verification failed on partial release: {reason}"

    return "INCOMPLETE_ADDITIVE", f"partial additive release ({len(grouped)}/21 verified assets present)"


def cmd_check_existing(args: argparse.Namespace) -> int:
    client = client_from_env()
    tag = os.environ["GITHUB_REF_NAME"]
    sha = os.environ["GITHUB_SHA"]
    version = os.environ["VERSION"]
    abi_version = os.environ["ABI_VERSION"]
    sdk_version = os.environ["SDK_VERSION"]
    server_url = os.environ.get("GITHUB_SERVER_URL", "https://github.com").rstrip("/")

    quoted_tag = urllib.parse.quote(tag, safe="")
    try:
        existing = client.get(f"releases/tags/{quoted_tag}", allow_404=True)
    except (RuntimeError, urllib.error.URLError) as exc:
        raise SystemExit(f"Fail-closed error querying existing release {tag}: {exc}")

    state, reason = classify_existing_release(
        client,
        existing,
        tag=tag,
        expected_sha=sha,
        version=version,
        abi_version=abi_version,
        sdk_version=sdk_version,
        server_url=server_url,
    )
    if state == "NOT_FOUND":
        return 0
    if state == "INCOMPLETE_ADDITIVE":
        print(
            f"Release {tag} is a verified partial public release ({reason}); "
            "proceeding to acquire/sign dist/ for additive-only completion (0 DELETEs)."
        )
        return 0
    if state == "HEALTHY":
        assert isinstance(existing, dict) and isinstance(existing.get("id"), int)
        promoted = None
        if "-" not in version:
            try:
                promoted = promote_latest_release(
                    client,
                    self_release_id=existing["id"],
                    tag=tag,
                    version=version,
                    server_url=server_url,
                )
            except (RuntimeError, urllib.error.URLError) as exc:
                raise SystemExit(f"Failed to promote existing healthy release {tag} to latest: {exc}")
        if args.marker:
            with open(args.marker, "w", encoding="utf-8") as fh:
                fh.write("noop=true\n")
        print(
            f"Release {tag} is already published and cryptographically verified "
            f"(all 21 assets and 7 Sigstore bundles valid; promoted_latest={promoted is not None}); "
            "skipping signing and upload (idempotent no-op)."
        )
        return 0

    raise SystemExit(
        f"Existing public release {tag} failed verification ({reason}); "
        "failing closed to avoid mutating an already-published release."
    )


# ---------------------------------------------------------------------------
# Subcommand: donor-acquire (fast-release donor acquisition)
# ---------------------------------------------------------------------------


def _write_github_output(pairs: dict[str, str]) -> None:
    gh_out = os.environ.get("GITHUB_OUTPUT", "")
    if not gh_out:
        return
    with open(gh_out, "a", encoding="utf-8") as fh:
        for k, v in pairs.items():
            fh.write(f"{k}={v}\n")


def _resolve_donor_metadata(client: GitHubClient, github_sha: str) -> tuple[str, str, str, str, str, str]:
    """Return `(version, abi_version, sdk_version, tag_tree_sha, tag_wf_sha256, tag_script_sha256)`.

    Uses env vars populated by `validate` when available (0 extra API calls in `fast-release`),
    or fetches metadata at `ref=github_sha` using `contents: read` (for `await-donor`).
    """
    env_vals = tuple(
        os.environ.get(k, "")
        for k in (
            "VERSION",
            "ABI_VERSION",
            "SDK_VERSION",
            "TAG_TREE_SHA",
            "TAG_WORKFLOW_SHA256",
            "TAG_SCRIPT_SHA256",
        )
    )
    if all(env_vals):
        return env_vals  # type: ignore[return-value]

    tag = os.environ.get("GITHUB_REF_NAME", "")
    m = TAG_RE.match(tag)
    if not m:
        raise SystemExit(f"release tag '{tag}' must match vx.x.x[-suffix]")
    version = os.environ.get("VERSION") or m.group(1)

    reqs = {
        "commit": (f"commits/{github_sha}", "json"),
        "versions": (f"contents/versions.toml?ref={github_sha}", "text"),
        "root_cargo": (f"contents/Cargo.toml?ref={github_sha}", "text"),
        "sdk_cargo": (f"contents/crates/hya-bundle-sdk/Cargo.toml?ref={github_sha}", "text"),
        "workflow": (f"contents/.github/workflows/release.yml?ref={github_sha}", "bytes"),
        "script": (f"contents/.github/scripts/release_ci.py?ref={github_sha}", "bytes"),
    }
    res: dict[str, Any] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
        futs = {k: pool.submit(client.get, p, mode=mode) for k, (p, mode) in reqs.items()}
        for k, fut in futs.items():
            try:
                res[k] = fut.result()
            except RuntimeError as exc:
                raise SystemExit(str(exc))

    abi_version = parse_toml_section_value(res["versions"], None, "abi_version")
    sdk_version = resolve_crate_version(res["root_cargo"], res["sdk_cargo"])
    if not abi_version:
        raise SystemExit("versions.toml abi_version is missing")
    if not sdk_version:
        raise SystemExit("crates/hya-bundle-sdk/Cargo.toml package version is missing")
    tag_tree_sha = res["commit"]["commit"]["tree"]["sha"]
    tag_wf_sha256 = hashlib.sha256(res["workflow"]).hexdigest()
    tag_script_sha256 = hashlib.sha256(res["script"]).hexdigest()
    return version, abi_version, sdk_version, tag_tree_sha, tag_wf_sha256, tag_script_sha256


def cmd_donor_acquire(args: argparse.Namespace) -> int:
    out_path = args.out_path
    client = client_from_env()
    github_sha = os.environ["GITHUB_SHA"]
    (
        version,
        abi_version,
        sdk_version,
        tag_tree_sha,
        tag_workflow_sha256,
        tag_script_sha256,
    ) = _resolve_donor_metadata(client, github_sha)
    current_run_id = int(os.environ["GITHUB_RUN_ID"])
    poll_timeout = (
        float(args.max_wait_seconds)
        if getattr(args, "max_wait_seconds", None) is not None
        else float(os.environ.get("DONOR_POLL_TIMEOUT_SECONDS", "900"))
    )
    poll_interval = float(os.environ.get("DONOR_POLL_INTERVAL_SECONDS", "5"))

    cache = DonorMetadataCache(
        client,
        anchor_sha=github_sha,
        anchor_tree_sha=tag_tree_sha,
        anchor_wf_sha256=tag_workflow_sha256,
        anchor_script_sha256=tag_script_sha256,
    )
    tried_completed_ids: set[int] = set()
    rejected_active_ids: set[int] = set()

    def download_and_verify_donor(run: dict[str, Any], artifacts_map: dict[str, str]) -> tuple[bool, str]:
        # Pre-check authoritative PR base SHA from run.pull_requests before downloading zip archives.
        if run.get("event") == "pull_request":
            if resolve_authoritative_pr_base_sha(run, client.repo) is None:
                return (
                    False,
                    f"pull_request donor run {run.get('id')} lacks an unambiguous run.pull_requests base.sha on main",
                )

        shutil.rmtree("artifacts", ignore_errors=True)
        shutil.rmtree("dist", ignore_errors=True)
        os.makedirs("artifacts", exist_ok=True)
        os.makedirs("dist", exist_ok=True)
        try:
            def fetch_and_unzip(item: tuple[str, str]) -> None:
                art_name, art_url = item
                data = client.get(
                    "",
                    mode="bytes",
                    full_url=art_url,
                    accept="application/vnd.github+json",
                    timeout=120,
                )
                dest = os.path.join("artifacts", art_name)
                os.makedirs(dest, exist_ok=True)
                safe_extract_zip(data, dest)

            with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
                list(pool.map(fetch_and_unzip, artifacts_map.items()))

            provs: list[tuple[str, Any]] = []
            for target in TARGETS:
                prov_path = os.path.join("artifacts", f"release-assets-{target}", f"build-provenance-{target}.json")
                if not os.path.isfile(prov_path):
                    raise ValueError(f"missing {prov_path}")
                with open(prov_path, "r", encoding="utf-8") as fh:
                    provs.append((target, json.load(fh)))

            ok, reason = verify_provenance_records(
                provs,
                run=run,
                expected_tree_sha=tag_tree_sha,
                expected_wf_sha256=tag_workflow_sha256,
                expected_script_sha256=tag_script_sha256,
                cache=cache,
            )
            if not ok:
                raise ValueError(reason)

            assemble_dist_from_artifacts("artifacts", "dist", version, abi_version, sdk_version)

            with open(out_path, "w", encoding="utf-8") as fh:
                json.dump(
                    {
                        "run_id": run["id"],
                        "event": run.get("event"),
                        "head_sha": run.get("head_sha"),
                    },
                    fh,
                )
            print(
                f"Verified donor hit: run {run['id']} "
                f"(event={run.get('event')}, head_sha={str(run.get('head_sha', ''))[:12]})"
            )
            return True, "ok"
        except (
            RuntimeError,
            urllib.error.HTTPError,
            urllib.error.URLError,
            zipfile.BadZipFile,
            OSError,
            ValueError,
            KeyError,
            json.JSONDecodeError,
        ) as exc:
            shutil.rmtree("artifacts", ignore_errors=True)
            shutil.rmtree("dist", ignore_errors=True)
            return False, str(exc)

    def is_active_producer_eligible(run: dict[str, Any]) -> bool:
        jobs_data = client.get(f"actions/runs/{run['id']}/jobs?per_page=100", optional=True)
        if not jobs_data:
            return False
        jobs = jobs_data.get("jobs", [])
        plan_jobs = [j for j in jobs if j.get("name") == "plan release build"]
        build_jobs = [j for j in jobs if j.get("name") == "build" or str(j.get("name", "")).startswith("build ")]

        bad_conclusions = ("failure", "cancelled", "timed_out", "skipped", "action_required")
        for pj in plan_jobs:
            if pj.get("status") == "completed" and pj.get("conclusion") in bad_conclusions:
                return False

        if (
            plan_jobs
            and all(pj.get("status") == "completed" for pj in plan_jobs)
            and build_jobs
            and all(bj.get("status") == "completed" and bj.get("conclusion") == "skipped" for bj in build_jobs)
        ):
            return False

        for bj in build_jobs:
            if bj.get("status") == "completed" and bj.get("conclusion") in bad_conclusions:
                return False
            for step in bj.get("steps", []):
                if step.get("name") == "Mode prebuild" and step.get("status") == "completed":
                    if step.get("conclusion") in ("skipped", "failure", "cancelled", "timed_out"):
                        return False
        return True

    deadline = time.monotonic() + max(0.0, poll_timeout)
    has_active_donor = False
    while True:
        # Phase 1: check exact-SHA completed runs FIRST (0 commits/<sha> calls on hit).
        exact_completed = client.get(
            f"actions/workflows/release.yml/runs?head_sha={github_sha}&status=completed&per_page=100"
        ).get("workflow_runs", [])
        for run in exact_completed:
            rid = run.get("id")
            if rid in tried_completed_ids or not is_allowed_donor_run(run, client.repo, current_run_id):
                continue
            if run.get("conclusion") != "success":
                continue
            artifacts = donor_artifacts_for_run(client, rid)
            if artifacts is None:
                tried_completed_ids.add(rid)
                continue
            ok, reason = download_and_verify_donor(run, artifacts)
            if ok:
                _write_github_output({"donor_ready": "true", "active_donor": "false"})
                return 0
            print(f"Discarding exact-SHA donor run {rid}: {reason}", flush=True)
            tried_completed_ids.add(rid)

        # Phase 2: paginate completed runs (up to 3 pages), check artifacts first, resolve trees with no cutoff.
        for page in (1, 2, 3):
            page_runs = client.get(
                f"actions/workflows/release.yml/runs?status=completed&per_page=100&page={page}"
            ).get("workflow_runs", [])
            eligible = [
                r
                for r in page_runs
                if r.get("id") not in tried_completed_ids
                and is_allowed_donor_run(r, client.repo, current_run_id)
                and r.get("conclusion") == "success"
            ]
            if eligible:
                with concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
                    art_results = list(pool.map(lambda r: (r, donor_artifacts_for_run(client, r["id"])), eligible))
                with_arts = []
                for run, arts in art_results:
                    if arts is None:
                        tried_completed_ids.add(run["id"])
                    else:
                        with_arts.append((run, arts))
                if with_arts:
                    cache.populate_trees([r.get("head_sha") for r, _ in with_arts])
                    for run, arts in with_arts:
                        h = run.get("head_sha")
                        if h != github_sha and cache.tree_cache.get(h) != tag_tree_sha:
                            tried_completed_ids.add(run["id"])
                            continue
                        ok, reason = download_and_verify_donor(run, arts)
                        if ok:
                            _write_github_output({"donor_ready": "true", "active_donor": "false"})
                            return 0
                        print(f"Discarding tree-matched donor run {run['id']}: {reason}", flush=True)
                        tried_completed_ids.add(run["id"])
            if len(page_runs) < 100:
                break

        # Phase 3: ALWAYS inspect active matching producer runs once (even when poll_timeout == 0)
        # so `fast-release` knows whether to hand off to unserialized `await-donor` or go straight to `build`.
        exact_recent = client.get(
            f"actions/workflows/release.yml/runs?head_sha={github_sha}&per_page=30"
        ).get("workflow_runs", [])
        all_recent = client.get("actions/workflows/release.yml/runs?per_page=100").get("workflow_runs", [])
        seen_active: set[int] = set()
        active_candidates = []
        for run in exact_recent + all_recent:
            rid = run.get("id")
            if rid in seen_active or rid in rejected_active_ids:
                continue
            seen_active.add(rid)
            if run.get("status") not in ACTIVE_STATUSES or not is_allowed_donor_run(run, client.repo, current_run_id):
                continue
            active_candidates.append(run)

        cache.populate_trees([r.get("head_sha") for r in active_candidates if r.get("head_sha") != github_sha])
        matching_active = []
        for run in active_candidates:
            h = run.get("head_sha")
            if h != github_sha and cache.tree_cache.get(h) != tag_tree_sha:
                continue
            if is_active_producer_eligible(run):
                matching_active.append(run)
            else:
                print(f"Ignoring non-producer active run {run['id']} (0s wait)", flush=True)
                rejected_active_ids.add(run["id"])

        has_active_donor = bool(matching_active)
        if matching_active and poll_timeout > 0.0 and time.monotonic() < deadline:
            ids = ", ".join(f"{r['id']}({r['status']})" for r in matching_active)
            print(f"Waiting for in-flight matching release pre-build run(s): {ids}", flush=True)
            time.sleep(min(poll_interval, max(0.0, deadline - time.monotonic())))
            continue

        break

    _write_github_output({"donor_ready": "false", "active_donor": "true" if has_active_donor else "false"})
    if has_active_donor:
        print("Matching in-flight release pre-build detected (active_donor=true); deferring wait outside release-publish.")
    else:
        print("No valid pre-built release-assets donor found (active_donor=false); falling back to build job.")
    return 0


# ---------------------------------------------------------------------------
# Subcommand: sign (parallel cosign sign-blob with retries)
# ---------------------------------------------------------------------------


def cmd_sign(args: argparse.Namespace) -> int:
    dist_dir = args.dist_dir
    signing_config = args.signing_config
    version = os.environ["VERSION"]
    abi_version = os.environ["ABI_VERSION"]
    sdk_version = os.environ["SDK_VERSION"]
    retry_sleep = float(os.environ.get("SIGN_RETRY_SLEEP_SECONDS", "15"))

    try:
        verify_dist_manifests(dist_dir, version=version, abi_version=abi_version, sdk_version=sdk_version)
    except ValueError as exc:
        raise SystemExit(f"Pre-sign ABI manifest verification failed: {exc}")

    sign_targets = [os.path.join(dist_dir, "SHA256SUMS")]
    for t in TARGETS:
        sign_targets.append(os.path.join(dist_dir, f"hya-abi-v3-kit-{abi_version}-{t}.tar.gz"))
    for t in TARGETS:
        sign_targets.append(os.path.join(dist_dir, f"hya-abi-v3-sdk-{sdk_version}-{t}.tar.gz"))

    def sign_one(archive_path: str) -> None:
        bundle_path = f"{archive_path}.sigstore.json"
        last_err = ""
        for attempt in range(1, 4):
            proc = subprocess.run(
                [
                    "cosign",
                    "sign-blob",
                    "--yes",
                    "--signing-config",
                    signing_config,
                    "--bundle",
                    bundle_path,
                    archive_path,
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode == 0 and os.path.isfile(bundle_path) and os.path.getsize(bundle_path) > 0:
                return
            last_err = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
            if attempt < 3:
                time.sleep(retry_sleep)
        raise RuntimeError(f"Failed to sign {archive_path} after 3 attempts: {last_err}")

    with concurrent.futures.ThreadPoolExecutor(max_workers=len(sign_targets)) as pool:
        futs = [pool.submit(sign_one, path) for path in sign_targets]
        errors: list[str] = []
        for fut in futs:
            try:
                fut.result()
            except Exception as exc:
                errors.append(str(exc))
        if errors:
            raise SystemExit("\n".join(errors))

    for path in sign_targets:
        bundle_path = f"{path}.sigstore.json"
        if not os.path.isfile(bundle_path) or os.path.getsize(bundle_path) == 0:
            raise SystemExit(f"Missing or empty Sigstore bundle {bundle_path}")
    print(f"Signed {len(sign_targets)} release assets with Rekor v2 Sigstore bundles.")
    return 0


# ---------------------------------------------------------------------------
# Subcommand: publish (fresh draft publish + fail-closed public guard + monotonic latest)
# ---------------------------------------------------------------------------


def list_all_releases(client: GitHubClient) -> list[dict[str, Any]]:
    """Paginate ALL `/repos/$REPO/releases?per_page=100` pages until exhausted."""
    all_releases: list[dict[str, Any]] = []
    page = 1
    while True:
        batch = client.get(f"releases?per_page=100&page={page}") or []
        all_releases.extend(batch)
        if len(batch) < 100:
            break
        page += 1
    return all_releases


def parse_stable_semver(tag_name: str | None) -> tuple[int, int, int] | None:
    m = STABLE_TAG_RE.match(tag_name or "")
    if not m:
        return None
    return (int(m.group(1)), int(m.group(2)), int(m.group(3)))


def _has_higher_stable_in_list(releases: list[dict[str, Any]], tag: str, cur_ver: tuple[int, int, int]) -> bool:
    for rel in releases:
        if rel.get("draft") or rel.get("prerelease"):
            continue
        other_tag = rel.get("tag_name") or ""
        if other_tag == tag:
            continue
        other_ver = parse_stable_semver(other_tag)
        if other_ver is not None and other_ver > cur_ver:
            return True
    return False


def _current_latest_stable_ver(client: GitHubClient) -> tuple[dict[str, Any] | None, tuple[int, int, int] | None]:
    latest = client.get("releases/latest", allow_404=True)
    if isinstance(latest, dict) and not latest.get("draft") and not latest.get("prerelease"):
        return latest, parse_stable_semver(latest.get("tag_name"))
    return None, None


def _verify_out_of_band_release_healthy(
    client: GitHubClient,
    release_obj: dict[str, Any],
    *,
    server_url: str = "https://github.com",
    expected_owner_id: str | None = None,
    ca_bundle_path: str | None = None,
    use_cosign: bool | None = None,
) -> tuple[bool, str]:
    """Verify an out-of-band published stable release before any recovery `make_latest=true` PATCH."""
    other_tag = release_obj.get("tag_name")
    other_id = release_obj.get("id")
    if not isinstance(other_tag, str) or not isinstance(other_id, int):
        return False, f"malformed release record: {release_obj!r}"
    m = TAG_RE.match(other_tag)
    if not m:
        return False, f"invalid tag_name {other_tag!r}"
    other_version = m.group(1)
    try:
        other_sha = resolve_live_tag_sha(client, other_tag)
        versions_txt = client.get(f"contents/versions.toml?ref={other_sha}", mode="text")
        root_cargo = client.get(f"contents/Cargo.toml?ref={other_sha}", mode="text")
        sdk_cargo = client.get(f"contents/crates/hya-bundle-sdk/Cargo.toml?ref={other_sha}", mode="text")
        fresh_rel = client.get(f"releases/{other_id}")
    except (TagVerificationError, RuntimeError, urllib.error.URLError) as exc:
        return False, str(exc)

    manifest_version = parse_toml_section_value(versions_txt, None, "version")
    abi_version = parse_toml_section_value(versions_txt, None, "abi_version")
    sdk_version = resolve_crate_version(root_cargo, sdk_cargo)
    if manifest_version != other_version:
        return False, f"versions.toml version {manifest_version!r} != {other_version!r}"
    if not abi_version:
        return False, "versions.toml missing abi_version"
    if not sdk_version:
        return False, "crates/hya-bundle-sdk/Cargo.toml missing package version"

    state, reason = classify_existing_release(
        client,
        fresh_rel,
        tag=other_tag,
        expected_sha=other_sha,
        version=other_version,
        abi_version=abi_version,
        sdk_version=sdk_version,
        server_url=server_url,
        expected_owner_id=expected_owner_id,
        ca_bundle_path=ca_bundle_path,
        use_cosign=use_cosign,
    )
    return (state == "HEALTHY"), reason


def promote_latest_release(
    client: GitHubClient,
    *,
    self_release_id: int,
    tag: str,
    version: str,
    server_url: str = "https://github.com",
    expected_owner_id: str | None = None,
    ca_bundle_path: str | None = None,
    use_cosign: bool | None = None,
) -> dict[str, Any] | None:
    """Monotonically promote `self_release_id` to `latest`, with post-PATCH verification
    and bounded (<= 3 attempts) recovery against out-of-band external writers.
    """
    if "-" in version:
        return None
    self_ver = parse_stable_semver(tag)
    if self_ver is None:
        return None

    # (1) Read GET /releases/latest FIRST: never demote a higher or equal `latest`.
    _, latest_ver = _current_latest_stable_ver(client)
    if latest_ver is not None and latest_ver >= self_ver:
        return None

    # (2) Paginate all releases: if ANY higher published stable exists, do NOT promote self.
    all_releases = list_all_releases(client)
    if _has_higher_stable_in_list(all_releases, tag, self_ver):
        return None

    # (3) Re-check GET /releases/latest right before PATCH: abort if `latest` moved to >= self_ver.
    _, pre_patch_latest_ver = _current_latest_stable_ver(client)
    if pre_patch_latest_ver is not None and pre_patch_latest_ver >= self_ver:
        return None

    # (4) Promote `self_release_id` to `latest`.
    patched = client.request(
        "PATCH",
        f"releases/{self_release_id}",
        payload={"make_latest": "true"},
    )

    # (5) Post-PATCH verification & bounded recovery (up to 3 attempts) against out-of-band external writers.
    def _read_top_and_latest() -> tuple[dict[str, Any], tuple[int, int, int], dict[str, Any] | None, tuple[int, int, int] | None]:
        rels = list_all_releases(client)
        cur_lat, cur_lat_ver = _current_latest_stable_ver(client)
        published_stable = [
            r
            for r in rels
            if not r.get("draft")
            and not r.get("prerelease")
            and parse_stable_semver(r.get("tag_name")) is not None
        ]
        if not published_stable:
            raise RuntimeError("post-PATCH latest verification found no published stable releases")
        top_rel = max(published_stable, key=lambda r: parse_stable_semver(r.get("tag_name")) or (0, 0, 0))
        top_v = parse_stable_semver(top_rel.get("tag_name"))
        assert top_v is not None
        return top_rel, top_v, cur_lat, cur_lat_ver

    for _attempt in range(3):
        top, top_ver, current_latest, current_latest_ver = _read_top_and_latest()
        if current_latest is not None and current_latest_ver == top_ver:
            return patched
        if current_latest_ver is not None and current_latest_ver > top_ver:
            # Never demote if GET /releases/latest is already newer than the paginated snapshot; re-read.
            continue

        top_id = top.get("id")
        if not isinstance(top_id, int):
            raise RuntimeError(f"post-PATCH top stable release {top.get('tag_name')!r} missing integer id")
        if top_id != self_release_id:
            healthy, reason = _verify_out_of_band_release_healthy(
                client,
                top,
                server_url=server_url,
                expected_owner_id=expected_owner_id,
                ca_bundle_path=ca_bundle_path,
                use_cosign=use_cosign,
            )
            if not healthy:
                raise RuntimeError(
                    f"post-PATCH latest verification detected out-of-band stable release "
                    f"{top.get('tag_name')} (id={top_id}) that failed health verification ({reason}); "
                    "failing closed"
                )

        _, recheck_ver = _current_latest_stable_ver(client)
        if recheck_ver is not None and recheck_ver >= top_ver:
            continue
        patched = client.request(
            "PATCH",
            f"releases/{top_id}",
            payload={"make_latest": "true"},
        )

    top, top_ver, current_latest, current_latest_ver = _read_top_and_latest()
    if current_latest is not None and current_latest_ver == top_ver:
        return patched
    raise RuntimeError(
        f"post-PATCH latest verification failed to converge to {top.get('tag_name')!r} after 3 attempts "
        f"(current latest={current_latest.get('tag_name') if isinstance(current_latest, dict) else None!r})"
    )


def cmd_publish(args: argparse.Namespace) -> int:
    client = client_from_env()
    tag = os.environ["GITHUB_REF_NAME"]
    sha = os.environ["GITHUB_SHA"]
    version = os.environ["VERSION"]
    abi_version = os.environ["ABI_VERSION"]
    sdk_version = os.environ["SDK_VERSION"]
    server_url = os.environ.get("GITHUB_SERVER_URL", "https://github.com").rstrip("/")
    notes_path = args.notes_path or os.environ.get("RELEASE_NOTES_PATH", "RELEASE_NOTES.md")
    dist_dir = args.dist_dir or os.environ.get("DIST_DIR", "dist")
    retry_sleep = float(os.environ.get("UPLOAD_RETRY_SLEEP_SECONDS", "2"))

    data_files, sig_pairs = expected_asset_groups(version, abi_version, sdk_version)
    sig_names = [s for s, _ in sig_pairs]
    checksum_files = ["ABI-SDK-SHA256SUMS", "SHA256SUMS"]
    payload_files = [name for name in data_files if name not in ("SHA256SUMS", "ABI-SDK-SHA256SUMS")]
    owned_asset_names = set(data_files) | set(sig_names)

    def local_meta_for(files: list[str]) -> dict[str, tuple[int, str]]:
        meta: dict[str, tuple[int, str]] = {}
        for name in files:
            path = os.path.join(dist_dir, name)
            if not os.path.isfile(path) or os.path.getsize(path) == 0:
                raise SystemExit(f"Expected local release asset missing or empty: {path}")
            meta[name] = (os.path.getsize(path), f"sha256:{sha256_file(path)}")
        return meta

    data_meta = local_meta_for(data_files)
    sig_meta = local_meta_for(sig_names)
    all_meta = {**data_meta, **sig_meta}
    try:
        verify_dist_manifests(dist_dir, version=version, abi_version=abi_version, sdk_version=sdk_version)
    except ValueError as exc:
        raise SystemExit(f"Pre-publish ABI manifest verification failed: {exc}")

    is_prerelease = "-" in version

    def promote_if_stable(release_id: int) -> dict[str, Any] | None:
        if is_prerelease:
            return None
        try:
            return promote_latest_release(
                client,
                self_release_id=release_id,
                tag=tag,
                version=version,
                server_url=server_url,
            )
        except (RuntimeError, urllib.error.URLError) as exc:
            raise SystemExit(f"Failed to promote release {tag} (id={release_id}) to latest: {exc}")

    def make_uploader(release_id: int, upload_url: str | None):
        upload_base = (
            re.sub(r"\{[^}]*\}$", "", upload_url)
            if upload_url
            else f"https://uploads.github.com/repos/{client.repo}/releases/{release_id}/assets"
        )

        def upload_one_asset(name: str) -> Any:
            if name not in owned_asset_names:
                raise RuntimeError(f"Refusing to upload non-owned asset {name!r}")
            path = os.path.join(dist_dir, name)
            with open(path, "rb") as fh:
                payload = fh.read()
            expected_size, expected_digest = all_meta[name]
            ctype = content_type_for(name)
            target_url = f"{upload_base}?name={urllib.parse.quote(name, safe='')}"
            for attempt in range(1, 4):
                try:
                    return client.request(
                        "POST",
                        None,
                        full_url=target_url,
                        raw_bytes=payload,
                        content_type=ctype,
                        timeout=180,
                    )
                except (RuntimeError, urllib.error.URLError, TimeoutError) as exc:
                    if attempt == 3:
                        raise SystemExit(f"Failed to upload release asset {name} after 3 attempts: {exc}")
                    time.sleep(retry_sleep)
                    refreshed = client.get(f"releases/{release_id}")
                    if not refreshed:
                        raise SystemExit(f"Refusing to continue uploading to release {release_id}: not found")
                    entries = assets_by_name(refreshed).get(name, [])
                    if len(entries) == 1:
                        a = entries[0]
                        digest_ok = a.get("digest") == expected_digest or (
                            name.endswith(".sigstore.json") and a.get("digest") is None
                        )
                        if a.get("state") == "uploaded" and a.get("size") == expected_size and digest_ok:
                            return a
                    if entries:
                        # Never call DELETE /releases/assets/<id>; fail closed without deleting assets.
                        raise SystemExit(
                            f"Release {release_id} has partial/conflicting asset state for {name}; failing closed without DELETE."
                        )

        return upload_one_asset

    def verify_uploaded_assets(
        release_obj: dict[str, Any],
        *,
        expected_data: list[str],
        expected_sigs: list[str],
    ) -> None:
        grouped = assets_by_name(release_obj)
        extra = sorted(set(grouped.keys()) - owned_asset_names)
        if extra:
            raise SystemExit(f"Verification failed: unexpected foreign release asset(s) {extra}")
        for name in expected_data:
            size, digest = data_meta[name]
            entries = grouped.get(name, [])
            if len(entries) != 1:
                raise SystemExit(f"Verification failed for {name}: expected 1 asset, found {len(entries)}")
            a = entries[0]
            if a.get("state") != "uploaded" or a.get("size") != size or a.get("digest") != digest:
                raise SystemExit(
                    f"Verification failed for {name}: state={a.get('state')}, size={a.get('size')}!={size}, "
                    f"digest={a.get('digest')}!={digest}"
                )
        for sig_name in expected_sigs:
            size, digest = sig_meta[sig_name]
            entries = grouped.get(sig_name, [])
            if len(entries) != 1:
                raise SystemExit(f"Verification failed for {sig_name}: expected 1 asset, found {len(entries)}")
            a = entries[0]
            if (
                a.get("state") != "uploaded"
                or a.get("size") != size
                or (a.get("size") or 0) <= 0
                or (a.get("digest") is not None and a.get("digest") != digest)
            ):
                raise SystemExit(
                    f"Verification failed for uploaded {sig_name}: state={a.get('state')}, "
                    f"size={a.get('size')}!={size}, digest={a.get('digest')}!={digest}"
                )

    def pending_phase_files(release_obj: dict[str, Any], phase_files: list[str]) -> list[str]:
        """Return filenames in `phase_files` not yet uploaded on `release_obj`; fail closed on any conflict."""
        grouped = assets_by_name(release_obj)
        extra = sorted(set(grouped.keys()) - owned_asset_names)
        if extra:
            raise SystemExit(f"Refusing to continue upload: unexpected foreign asset(s) {extra}")
        missing: list[str] = []
        for name in phase_files:
            entries = grouped.get(name, [])
            if not entries:
                missing.append(name)
                continue
            if len(entries) != 1:
                raise SystemExit(f"Conflicting duplicate asset {name!r} on release; failing closed without DELETE.")
            a = entries[0]
            expected_size, expected_digest = all_meta[name]
            digest_ok = a.get("digest") == expected_digest or (
                name.endswith(".sigstore.json") and a.get("digest") is None
            )
            if a.get("state") != "uploaded" or a.get("size") != expected_size or not digest_ok:
                raise SystemExit(
                    f"Conflicting existing asset {name!r} on release (size={a.get('size')}!={expected_size}, "
                    f"digest={a.get('digest')}!={expected_digest}); failing closed without DELETE."
                )
        return missing

    # Lookup existing public release (O(1)) and enforce 4-state guard BEFORE any mutation.
    quoted_tag = urllib.parse.quote(tag, safe="")
    try:
        existing_pub = client.get(f"releases/tags/{quoted_tag}", allow_404=True)
    except (RuntimeError, urllib.error.URLError) as exc:
        raise SystemExit(f"Fail-closed error querying existing release {tag}: {exc}")

    rel_state, reason = classify_existing_release(
        client,
        existing_pub,
        tag=tag,
        expected_sha=sha,
        version=version,
        abi_version=abi_version,
        sdk_version=sdk_version,
        server_url=server_url,
    )
    if rel_state == "HEALTHY":
        assert isinstance(existing_pub, dict) and isinstance(existing_pub.get("id"), int)
        promoted = promote_if_stable(existing_pub["id"])
        print(
            f"Release {tag} is already published and cryptographically verified "
            f"(all 21 assets and 7 Sigstore bundles valid; promoted_latest={promoted is not None}; idempotent no-op)."
        )
        return 0

    with open(notes_path, "r", encoding="utf-8") as fh:
        release_notes = fh.read()

    if rel_state == "INCOMPLETE_ADDITIVE":
        assert isinstance(existing_pub, dict) and isinstance(existing_pub.get("id"), int)
        pub_id = existing_pub["id"]
        try:
            verify_live_tag_sha(client, tag, sha)
            resolved_owner_id = resolve_expected_owner_id(client, client.repo)
        except (TagVerificationError, RuntimeError, urllib.error.URLError) as exc:
            raise SystemExit(f"Aborting additive release completion for {tag}: {exc}")

        # Verify EVERY already-present asset on the public release matches our verified dist/
        # (matching SHA-256 digest for data/manifests; full Sigstore verification over dist/ blob for .sigstore.json)
        # BEFORE performing any additive upload (0 DELETEs!).
        grouped = assets_by_name(existing_pub)
        extra = sorted(set(grouped.keys()) - owned_asset_names)
        if extra:
            raise SystemExit(f"Existing partial release {tag} has foreign asset(s) {extra}; failing closed.")
        for name, entries in grouped.items():
            if len(entries) != 1:
                raise SystemExit(f"Existing partial release {tag} has duplicate asset {name!r}; failing closed.")
            a = entries[0]
            if a.get("state") != "uploaded" or (a.get("size") or 0) <= 0:
                raise SystemExit(f"Existing partial release {tag} has incomplete asset {name!r}; failing closed.")
            if name in data_meta:
                exp_size, exp_digest = data_meta[name]
                if a.get("size") != exp_size or a.get("digest") != exp_digest:
                    raise SystemExit(
                        f"Existing partial release {tag} asset {name!r} does not match verified dist/ "
                        f"(size={a.get('size')}!={exp_size}, digest={a.get('digest')}!={exp_digest}); "
                        "failing closed with 0 mutations."
                    )

        present_sig_pairs = [(s, t) for s, t in sig_pairs if s in grouped]
        downloaded_sigs: dict[str, bytes] = {}
        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(present_sig_pairs))) as pool:
                futs = {
                    s: pool.submit(_download_release_asset, client, grouped[s][0])
                    for s, _ in present_sig_pairs
                }
                for s, fut in futs.items():
                    downloaded_sigs[s] = fut.result()
        except (RuntimeError, urllib.error.URLError, ValueError, OSError) as exc:
            raise SystemExit(f"Failed downloading existing signature assets on {tag}: {exc}")

        if present_sig_pairs and os.environ.get("RELEASE_CI_SKIP_COSIGN_VERIFY") != "1" and shutil.which("cosign") is not None:
            init_proc = subprocess.run(["cosign", "initialize"], capture_output=True, text=True, check=False)
            if init_proc.returncode != 0:
                raise SystemExit(f"cosign initialize failed: {init_proc.stderr.strip() or init_proc.stdout.strip()}")

        for sig_name, target_name in present_sig_pairs:
            with open(os.path.join(dist_dir, target_name), "rb") as fh:
                dist_blob = fh.read()
            dist_hex = hashlib.sha256(dist_blob).hexdigest()
            ok, sig_reason = verify_sigstore_bundle(
                downloaded_sigs[sig_name],
                repo=client.repo,
                tag=tag,
                expected_sha=sha,
                expected_owner_id=resolved_owner_id,
                blob_bytes=dist_blob,
                expected_digest_hex=dist_hex,
                server_url=server_url,
            )
            if not ok:
                raise SystemExit(
                    f"Existing partial release {tag} signature {sig_name!r} does not verify against dist/{target_name} "
                    f"({sig_reason}); failing closed with 0 mutations."
                )

        # Additively upload ONLY the missing files in signature-first, checksums-last order (0 DELETEs!).
        upload_pub = make_uploader(pub_id, existing_pub.get("upload_url"))
        for phase_files, workers in (
            ([s for s in sig_names if s not in grouped], len(sig_names)),
            ([p for p in payload_files if p not in grouped], 6),
            ([c for c in checksum_files if c not in grouped], len(checksum_files)),
        ):
            if not phase_files:
                continue
            with concurrent.futures.ThreadPoolExecutor(max_workers=min(workers, len(phase_files))) as pool:
                futs = [pool.submit(upload_pub, name) for name in phase_files]
                for fut in futs:
                    fut.result()

        client.request(
            "PATCH",
            f"releases/{pub_id}",
            payload={
                "name": tag,
                "body": release_notes,
                "prerelease": is_prerelease,
                "make_latest": "false",
            },
        )
        completed_pub = client.get(f"releases/{pub_id}")
        final_state, final_reason = classify_existing_release(
            client,
            completed_pub,
            tag=tag,
            expected_sha=sha,
            version=version,
            abi_version=abi_version,
            sdk_version=sdk_version,
            server_url=server_url,
        )
        if final_state != "HEALTHY":
            raise SystemExit(
                f"Additive completion of public release {tag} (id={pub_id}) failed final verification "
                f"({final_reason}); failing closed."
            )
        promoted = promote_if_stable(pub_id)
        print(
            f"Completed partial public release {tag} additively (id={pub_id}, 0 DELETEs, "
            f"all 21 assets verified HEALTHY, promoted_latest={promoted is not None})."
        )
        return 0

    if rel_state != "NOT_FOUND":
        raise SystemExit(
            f"Existing public release {tag} failed verification ({reason}); "
            "refusing to delete or mutate assets on an already-published release (fail-closed)."
        )

    # Verify live git tag existence & peeled commit SHA BEFORE creating a fresh draft.
    try:
        verify_live_tag_sha(client, tag, sha)
    except TagVerificationError as exc:
        raise SystemExit(f"Aborting release publish: {exc}")

    # Always stage into a fresh draft: true release with explicit staging title
    # (NEVER mutate pre-existing drafts or DELETE assets).
    my_draft = client.request(
        "POST",
        "releases",
        payload={
            "tag_name": tag,
            "target_commitish": sha,
            "name": f"[CI staging — do not publish] {tag}",
            "body": release_notes,
            "draft": True,
            "prerelease": is_prerelease,
        },
    )
    if not my_draft or my_draft.get("draft") is not True or not my_draft.get("id"):
        raise SystemExit(f"Expected new draft release for {tag}, got: {my_draft}")

    my_draft_id = my_draft["id"]
    upload_one_asset = make_uploader(my_draft_id, my_draft.get("upload_url"))

    # Phase 1: upload all 7 `.sigstore.json` signatures FIRST.
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(sig_names)) as pool:
        futs = [pool.submit(upload_one_asset, name) for name in sig_names]
        for fut in futs:
            fut.result()

    phase1_rel = client.get(f"releases/{my_draft_id}")
    if not phase1_rel or phase1_rel.get("draft") not in (True, False):
        raise SystemExit(
            f"Aborting publish before Phase 2: release {my_draft_id} for {tag} has indeterminate state "
            f"(draft={phase1_rel.get('draft') if isinstance(phase1_rel, dict) else None})"
        )
    verify_uploaded_assets(phase1_rel, expected_data=[], expected_sigs=sig_names)

    # Phase 2: upload any remaining archives & standalone manifests (even if my_draft_id was
    # externally published mid-upload, finish uploading instead of stranding at 7/21 assets).
    phase2_pending = pending_phase_files(phase1_rel, payload_files)
    if phase2_pending:
        with concurrent.futures.ThreadPoolExecutor(max_workers=min(6, len(phase2_pending))) as pool:
            futs = [pool.submit(upload_one_asset, name) for name in phase2_pending]
            for fut in futs:
                fut.result()

    phase2_rel = client.get(f"releases/{my_draft_id}")
    if not phase2_rel or phase2_rel.get("draft") not in (True, False):
        raise SystemExit(
            f"Aborting publish before Phase 3: release {my_draft_id} for {tag} has indeterminate state "
            f"(draft={phase2_rel.get('draft') if isinstance(phase2_rel, dict) else None})"
        )
    verify_uploaded_assets(phase2_rel, expected_data=payload_files, expected_sigs=sig_names)

    # Phase 3: upload ABI-SDK-SHA256SUMS and SHA256SUMS LAST (never strand at 19/21 assets).
    phase3_pending = pending_phase_files(phase2_rel, checksum_files)
    if phase3_pending:
        with concurrent.futures.ThreadPoolExecutor(max_workers=len(phase3_pending)) as pool:
            futs = [pool.submit(upload_one_asset, name) for name in phase3_pending]
            for fut in futs:
                fut.result()

    verified = client.get(f"releases/{my_draft_id}")
    if not verified:
        raise SystemExit(f"Refusing to publish release {my_draft_id} for {tag}: draft not found")
    if verified.get("draft") is False:
        # Staging draft was published externally mid-upload: we finished uploading all 21 assets
        # (signatures first, checksums last, 0 DELETEs). Now verify live tag, restore final title/body/prerelease,
        # require full HEALTHY classification (catches any foreign/corrupt injection), and promote latest.
        verify_uploaded_assets(verified, expected_data=data_files, expected_sigs=sig_names)
        try:
            verify_live_tag_sha(client, tag, sha)
        except TagVerificationError as exc:
            raise SystemExit(f"Aborting metadata finalization for externally published release {my_draft_id}: {exc}")
        client.request(
            "PATCH",
            f"releases/{my_draft_id}",
            payload={
                "name": tag,
                "body": release_notes,
                "prerelease": is_prerelease,
                "make_latest": "false",
            },
        )
        verified_pub = client.get(f"releases/{my_draft_id}")
        ext_state, ext_reason = classify_existing_release(
            client,
            verified_pub,
            tag=tag,
            expected_sha=sha,
            version=version,
            abi_version=abi_version,
            sdk_version=sdk_version,
            server_url=server_url,
        )
        if ext_state == "HEALTHY":
            promoted = promote_if_stable(my_draft_id)
            print(
                f"Release {tag} (id={my_draft_id}) was published externally mid-upload; "
                f"completed all 21 assets additively (0 DELETEs), restored release metadata, "
                f"and passed full cryptographic verification (promoted_latest={promoted is not None})."
            )
            return 0
        raise SystemExit(
            f"Draft {my_draft_id} for {tag} was published externally and failed verification ({ext_reason}); "
            "failing closed."
        )
    if verified.get("draft") is not True:
        raise SystemExit(
            f"Refusing to publish release {my_draft_id} for {tag}: indeterminate draft={verified.get('draft')!r}"
        )
    verify_uploaded_assets(verified, expected_data=data_files, expected_sigs=sig_names)

    # Re-verify live git tag right before final PATCH draft: false.
    try:
        verify_live_tag_sha(client, tag, sha)
    except TagVerificationError as exc:
        raise SystemExit(f"Aborting final publish (leaving unpublished draft {my_draft_id}): {exc}")

    # Phase 4: atomically publish with make_latest="false" first (never move `latest` backward).
    try:
        published = client.request(
            "PATCH",
            f"releases/{my_draft_id}",
            payload={
                "tag_name": tag,
                "name": tag,
                "body": release_notes,
                "draft": False,
                "prerelease": is_prerelease,
                "make_latest": "false",
            },
        )
    except GitHubAPIError as exc:
        if exc.status_code == 422:
            raced_pub = client.get(f"releases/tags/{quoted_tag}", allow_404=True)
            if (
                isinstance(raced_pub, dict)
                and raced_pub.get("draft") is False
                and raced_pub.get("id") not in (None, my_draft_id)
            ):
                public_id = raced_pub["id"]
                # Delete ONLY `my_draft_id` created in this process, after confirming it is still draft==True.
                try:
                    my_draft_check = client.get(f"releases/{my_draft_id}", allow_404=True)
                    if isinstance(my_draft_check, dict) and my_draft_check.get("draft") is True:
                        client.request("DELETE", f"releases/{my_draft_id}", allow_404=True)
                except (RuntimeError, urllib.error.URLError) as del_exc:
                    print(
                        f"Warning: failed to delete superseded draft {my_draft_id}: {del_exc}",
                        file=sys.stderr,
                    )
                raced_state, raced_reason = classify_existing_release(
                    client,
                    raced_pub,
                    tag=tag,
                    expected_sha=sha,
                    version=version,
                    abi_version=abi_version,
                    sdk_version=sdk_version,
                    server_url=server_url,
                )
                if raced_state == "HEALTHY":
                    promoted = promote_if_stable(public_id)
                    print(
                        f"Release {tag} was concurrently published (id={public_id}) and passed full "
                        f"cryptographic verification (promoted_latest={promoted is not None}); "
                        f"cleaned up superseded draft {my_draft_id}."
                    )
                    return 0
                raise SystemExit(
                    f"Concurrent public release {tag} (id={public_id}) failed verification ({raced_reason}); "
                    f"cleaned up superseded draft {my_draft_id} and failing closed."
                )
        raise SystemExit(str(exc))

    if (
        not published
        or published.get("draft") is not False
        or published.get("tag_name") != tag
        or published.get("id") != my_draft_id
    ):
        raise SystemExit(
            f"Atomic publish failed for {tag}: response draft={published.get('draft') if published else None}"
        )

    # Phase 5: monotonic `latest` promotion with post-PATCH verification & bounded recovery.
    promoted = promote_if_stable(my_draft_id)

    print(
        f"Published release {tag} (id={my_draft_id}, prerelease={is_prerelease}, "
        f"promoted_latest={promoted is not None}, assets=21)"
    )
    return 0


# ---------------------------------------------------------------------------
# Subcommand: plan (plan job)
# ---------------------------------------------------------------------------


def cmd_plan(_args: argparse.Namespace) -> int:
    client = client_from_env()
    check_sha = os.environ["CHECK_SHA"]
    event_name = os.environ["EVENT_NAME"]
    push_before = os.environ.get("PUSH_BEFORE", "")
    current_run_id = int(os.environ["GITHUB_RUN_ID"])

    def metadata_aligns(
        version: str,
        versions_txt: str,
        root_cargo: str,
        backend_cargo: str,
        frontend_txt: str,
        changelog_txt: str,
    ) -> bool:
        if not version or not VERSION_RE.match(version):
            return False
        cargo_version = resolve_crate_version(root_cargo, backend_cargo)
        minimum_backend = parse_toml_section_value(versions_txt, None, "minimum_backend_version")
        fe_ver_m = re.search(r'export const frontendVersion\s*=\s*"([^"]+)"', frontend_txt)
        fe_min_m = re.search(r'export const minimumBackendVersion\s*=\s*"([^"]+)"', frontend_txt)
        frontend_version = fe_ver_m.group(1) if fe_ver_m else None
        frontend_minimum = fe_min_m.group(1) if fe_min_m else None
        if cargo_version != version or frontend_version != version:
            return False
        if not minimum_backend or frontend_minimum != minimum_backend:
            return False
        if semver_core(version) < semver_core(minimum_backend):
            return False
        first_heading = next((line for line in changelog_txt.splitlines() if line.startswith("# ")), "")
        return bool(changelog_txt.strip()) and first_heading == f"# {version}"

    def tag_exists_exact(version: str) -> bool:
        expected = f"refs/tags/v{version}"
        data = client.get(f"git/ref/tags/v{version}", allow_404=True)
        if isinstance(data, dict):
            return data.get("ref") == expected
        if isinstance(data, list):
            return any(item.get("ref") == expected for item in data)
        return False

    def verify_donor_run(
        run: dict[str, Any],
        artifacts_map: dict[str, str],
        tree_sha: str,
        expected_wf_sha256: str,
        expected_script_sha256: str,
        cache: DonorMetadataCache,
    ) -> bool:
        if run.get("event") == "pull_request":
            if resolve_authoritative_pr_base_sha(run, client.repo) is None:
                return False

        def read_prov(target: str) -> tuple[str, Any]:
            art_url = artifacts_map[f"release-assets-{target}"]
            raw_zip = client.get(
                "",
                mode="bytes",
                full_url=art_url,
                accept="application/vnd.github+json",
                timeout=120,
            )
            prov_name = f"build-provenance-{target}.json"
            with zipfile.ZipFile(io.BytesIO(raw_zip)) as zf:
                with zf.open(prov_name, "r") as fh:
                    return target, json.loads(fh.read().decode("utf-8"))

        try:
            with concurrent.futures.ThreadPoolExecutor(max_workers=3) as pool:
                provs = list(pool.map(read_prov, TARGETS))
        except (
            RuntimeError,
            urllib.error.HTTPError,
            urllib.error.URLError,
            zipfile.BadZipFile,
            KeyError,
            json.JSONDecodeError,
            OSError,
        ):
            return False

        ok, _ = verify_provenance_records(
            provs,
            run=run,
            expected_tree_sha=tree_sha,
            expected_wf_sha256=expected_wf_sha256,
            expected_script_sha256=expected_script_sha256,
            cache=cache,
        )
        return ok

    def has_prebuilt_donor(
        tree_sha: str, expected_wf_sha256: str, expected_script_sha256: str
    ) -> bool:
        cache = DonorMetadataCache(
            client,
            anchor_sha=check_sha,
            anchor_tree_sha=tree_sha,
            anchor_wf_sha256=expected_wf_sha256,
            anchor_script_sha256=expected_script_sha256,
        )
        seen_ids: set[int] = set()

        # Phase 1: exact-SHA completed runs FIRST.
        exact = client.get(
            f"actions/workflows/release.yml/runs?head_sha={check_sha}&status=completed&per_page=100"
        ).get("workflow_runs", [])
        for run in exact:
            rid = run.get("id")
            if rid in seen_ids or not is_allowed_donor_run(run, client.repo, current_run_id):
                continue
            seen_ids.add(rid)
            if run.get("conclusion") != "success":
                continue
            arts = donor_artifacts_for_run(client, rid)
            if arts and verify_donor_run(
                run, arts, tree_sha, expected_wf_sha256, expected_script_sha256, cache
            ):
                print(f"Existing verified exact-SHA donor run {rid} already covers tree {tree_sha[:12]}")
                return True

        # Phase 2: paginate up to 3 pages of completed runs.
        for page in (1, 2, 3):
            page_runs = client.get(
                f"actions/workflows/release.yml/runs?status=completed&per_page=100&page={page}"
            ).get("workflow_runs", [])
            eligible = []
            for run in page_runs:
                rid = run.get("id")
                if rid in seen_ids or not is_allowed_donor_run(run, client.repo, current_run_id):
                    continue
                seen_ids.add(rid)
                if run.get("conclusion") == "success":
                    eligible.append(run)
            if eligible:
                with concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
                    art_pairs = list(pool.map(lambda r: (r, donor_artifacts_for_run(client, r["id"])), eligible))
                with_arts = [(r, a) for r, a in art_pairs if a is not None]
                cache.populate_trees([r.get("head_sha") for r, _ in with_arts])
                for run, arts in with_arts:
                    h = run.get("head_sha")
                    if h != check_sha and cache.tree_cache.get(h) != tree_sha:
                        continue
                    if verify_donor_run(
                        run, arts, tree_sha, expected_wf_sha256, expected_script_sha256, cache
                    ):
                        print(f"Existing verified donor run {run['id']} already covers tree {tree_sha[:12]}")
                        return True
            if len(page_runs) < 100:
                break
        return False

    def is_warm_cache_path(path: str) -> bool:
        return (
            path in ("Cargo.lock", "Cargo.toml", "rust-toolchain.toml", ".github/workflows/release.yml")
            or path.endswith("/Cargo.toml")
        )

    requests_map = {
        "commit": (f"commits/{check_sha}", "json"),
        "versions": (f"contents/versions.toml?ref={check_sha}", "text"),
        "root_cargo": (f"contents/Cargo.toml?ref={check_sha}", "text"),
        "backend_cargo": (f"contents/crates/hya-backend/Cargo.toml?ref={check_sha}", "text"),
        "frontend": (f"contents/packages/hya-tui/frontend-version.ts?ref={check_sha}", "text"),
        "changelog": (f"contents/CHANGELOG.md?ref={check_sha}", "text"),
        "workflow": (f"contents/.github/workflows/release.yml?ref={check_sha}", "bytes"),
        "script": (f"contents/.github/scripts/release_ci.py?ref={check_sha}", "bytes"),
    }
    res: dict[str, Any] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        futs = {k: pool.submit(client.get, p, mode=mode) for k, (p, mode) in requests_map.items()}
        for k, fut in futs.items():
            try:
                res[k] = fut.result()
            except RuntimeError as exc:
                raise SystemExit(str(exc))

    tree_sha = res["commit"]["commit"]["tree"]["sha"]
    expected_wf_sha256 = hashlib.sha256(res["workflow"]).hexdigest()
    expected_script_sha256 = hashlib.sha256(res["script"]).hexdigest()
    version = parse_toml_section_value(res["versions"], None, "version") or ""
    aligned = metadata_aligns(
        version,
        res["versions"],
        res["root_cargo"],
        res["backend_cargo"],
        res["frontend"],
        res["changelog"],
    )
    tagged = tag_exists_exact(version) if version else True

    mode = "skip"
    if not tagged and aligned:
        mode = (
            "skip"
            if has_prebuilt_donor(tree_sha, expected_wf_sha256, expected_script_sha256)
            else "prebuild"
        )
    elif event_name in ("schedule", "workflow_dispatch"):
        mode = "warm-cache"
    elif event_name == "push":
        if not push_before or set(push_before) == {"0"}:
            mode = "warm-cache"
        else:
            cmp_data = client.get(f"compare/{push_before}...{check_sha}", optional=True)
            if cmp_data is None:
                mode = "warm-cache"
            else:
                files = [f.get("filename", "") for f in cmp_data.get("files", [])]
                mode = "warm-cache" if any(is_warm_cache_path(p) for p in files) else "skip"
    else:
        mode = "skip"

    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as fh:
        fh.write(f"mode={mode}\n")
        fh.write(f"version={version}\n")
    print(
        f"plan: event={event_name} sha={check_sha[:12]} tree={tree_sha[:12]} "
        f"version={version} tagged={tagged} aligned={aligned} -> mode={mode}"
    )
    return 0


# ---------------------------------------------------------------------------
# Subcommand: abi-verify (build job)
# ---------------------------------------------------------------------------


def cmd_abi_verify(args: argparse.Namespace) -> int:
    with open(args.abi_info, "r", encoding="utf-8") as fh:
        binary = json.load(fh)
    assert binary.pop("hya_version") == args.version, "hya_version mismatch"
    assert binary["abi_major"] == 3
    assert binary.get("target") == args.target, f"target mismatch: {binary.get('target')!r} != {args.target!r}"
    interfaces = binary["interfaces"]
    revisions = binary["revisions"]
    assert interfaces["hya.native.v3.host.SessionStore"] == 1
    assert revisions["hya.native.v3.host.SessionStore"] >= 1
    assert interfaces.keys() == revisions.keys()
    with open(args.out_manifest, "w", encoding="utf-8") as fh:
        json.dump(binary, fh, indent=2)
        fh.write("\n")
    with tarfile.open(args.sdk_archive, "r:gz") as tf:
        extracted = tf.extractfile("abi-manifest.json")
        assert extracted is not None, "missing abi-manifest.json in SDK archive"
        sdk_manifest = json.load(extracted)
    assert sdk_manifest["abi_major"] == binary["abi_major"], sdk_manifest
    assert sdk_manifest["target"] == args.target, sdk_manifest
    return 0


# ---------------------------------------------------------------------------
# Subcommand: deterministic-tar (Finding 4 — portable Linux/macOS deterministic tar)
# ---------------------------------------------------------------------------


def write_deterministic_tar(root_dir: str, package_dir: str, out_stream: Any) -> None:
    """Write a deterministic PAX tar stream of `root_dir/package_dir` in sorted POSIX order."""
    base = pathlib.Path(root_dir)
    pkg_root = base / package_dir
    if not pkg_root.exists():
        raise FileNotFoundError(f"package directory does not exist: {pkg_root}")

    rel_entries: list[str] = []
    for dirpath, dirnames, filenames in os.walk(pkg_root, followlinks=False):
        dirnames.sort()
        filenames.sort()
        rel_dir = os.path.relpath(dirpath, base).replace(os.sep, "/")
        rel_entries.append(rel_dir)
        for name in filenames:
            rel_entries.append(f"{rel_dir}/{name}")
        for name in dirnames:
            full_sub = os.path.join(dirpath, name)
            if os.path.islink(full_sub):
                rel_entries.append(f"{rel_dir}/{name}")

    rel_entries = sorted(set(rel_entries), key=lambda p: p.encode("utf-8"))

    with tarfile.open(fileobj=out_stream, mode="w|", format=tarfile.PAX_FORMAT) as tf:
        for arcname in rel_entries:
            full_path = os.path.join(root_dir, arcname)
            ti = tf.gettarinfo(full_path, arcname=arcname)
            ti.uid = 0
            ti.gid = 0
            ti.uname = ""
            ti.gname = ""
            ti.mtime = DETERMINISTIC_MTIME
            ti.pax_headers = {}
            if ti.isfile():
                with open(full_path, "rb") as fh:
                    tf.addfile(ti, fh)
            else:
                tf.addfile(ti)


def cmd_deterministic_tar(args: argparse.Namespace) -> int:
    write_deterministic_tar(args.root_dir, args.package_dir, sys.stdout.buffer)
    sys.stdout.buffer.flush()
    return 0


# ---------------------------------------------------------------------------
# Subcommand: build-provenance (build job — Finding 3)
# ---------------------------------------------------------------------------


def cmd_build_provenance(args: argparse.Namespace) -> int:
    tree_sha = subprocess.check_output(["git", "rev-parse", "HEAD^{tree}"], text=True).strip()
    workspace = os.environ.get("GITHUB_WORKSPACE", ".")
    wf_path = os.path.join(workspace, ".github", "workflows", "release.yml")
    script_path = os.path.join(workspace, ".github", "scripts", "release_ci.py")
    with open(wf_path, "rb") as fh:
        wf_sha256 = hashlib.sha256(fh.read()).hexdigest()
    with open(script_path, "rb") as fh:
        script_sha256 = hashlib.sha256(fh.read()).hexdigest()
    provenance = {
        "target": args.target,
        "source_tree_sha": tree_sha,
        "release_workflow_sha256": wf_sha256,
        "release_script_sha256": script_sha256,
        "event_name": os.environ["GITHUB_EVENT_NAME"],
        "pr_base_sha": os.environ.get("PR_BASE_SHA", ""),
    }
    with open(args.out_path, "w", encoding="utf-8") as fh:
        json.dump(provenance, fh, indent=2, sort_keys=True)
        fh.write("\n")
    return 0


# ---------------------------------------------------------------------------
# Subcommand: fallback-prepare (fallback-release job)
# ---------------------------------------------------------------------------


def cmd_fallback_prepare(args: argparse.Namespace) -> int:
    version = args.version
    meta_env_path = args.meta_env
    client = client_from_env()
    sha = os.environ["GITHUB_SHA"]

    paths = {
        "changelog": f"contents/CHANGELOG.md?ref={sha}",
        "versions": f"contents/versions.toml?ref={sha}",
        "root_cargo": f"contents/Cargo.toml?ref={sha}",
        "sdk_cargo": f"contents/crates/hya-bundle-sdk/Cargo.toml?ref={sha}",
    }
    res: dict[str, str] = {}
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        futs = {k: pool.submit(client.get, p, mode="text") for k, p in paths.items()}
        for k, fut in futs.items():
            try:
                res[k] = fut.result()
            except RuntimeError as exc:
                raise SystemExit(str(exc))

    abi_version = parse_toml_section_value(res["versions"], None, "abi_version")
    sdk_version = resolve_crate_version(res["root_cargo"], res["sdk_cargo"])
    if not abi_version:
        raise SystemExit("versions.toml abi_version is missing")
    if not sdk_version:
        raise SystemExit("crates/hya-bundle-sdk/Cargo.toml package version is missing")

    with open("RELEASE_NOTES.md", "w", encoding="utf-8") as fh:
        fh.write(render_release_notes(res["changelog"], version))

    try:
        assemble_dist_from_artifacts("artifacts", "dist", version, abi_version, sdk_version)
    except ValueError as exc:
        raise SystemExit(str(exc))

    with open(meta_env_path, "w", encoding="utf-8") as fh:
        fh.write(f"ABI_VERSION={abi_version}\n")
        fh.write(f"SDK_VERSION={sdk_version}\n")
    print(f"Verified 14 fallback release assets (abi={abi_version}, sdk={sdk_version})")
    return 0


# ---------------------------------------------------------------------------
# CLI Entrypoint
# ---------------------------------------------------------------------------


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_val = sub.add_parser("validate")
    p_val.set_defaults(func=cmd_validate)

    p_chk = sub.add_parser("check-existing")
    p_chk.add_argument("--marker", default="")
    p_chk.set_defaults(func=cmd_check_existing)

    p_acq = sub.add_parser("donor-acquire")
    p_acq.add_argument("out_path")
    p_acq.add_argument("--max-wait-seconds", type=float, default=None)
    p_acq.set_defaults(func=cmd_donor_acquire)

    p_sign = sub.add_parser("sign")
    p_sign.add_argument("--signing-config", required=True)
    p_sign.add_argument("--dist-dir", default="dist")
    p_sign.set_defaults(func=cmd_sign)

    p_pub = sub.add_parser("publish")
    p_pub.add_argument("--notes-path", default="")
    p_pub.add_argument("--dist-dir", default="")
    p_pub.set_defaults(func=cmd_publish)

    p_plan = sub.add_parser("plan")
    p_plan.set_defaults(func=cmd_plan)

    p_abi = sub.add_parser("abi-verify")
    p_abi.add_argument("abi_info")
    p_abi.add_argument("out_manifest")
    p_abi.add_argument("version")
    p_abi.add_argument("target")
    p_abi.add_argument("sdk_archive")
    p_abi.set_defaults(func=cmd_abi_verify)

    p_tar = sub.add_parser("deterministic-tar")
    p_tar.add_argument("root_dir")
    p_tar.add_argument("package_dir")
    p_tar.set_defaults(func=cmd_deterministic_tar)

    p_prov = sub.add_parser("build-provenance")
    p_prov.add_argument("out_path")
    p_prov.add_argument("target")
    p_prov.set_defaults(func=cmd_build_provenance)

    p_fb = sub.add_parser("fallback-prepare")
    p_fb.add_argument("version")
    p_fb.add_argument("meta_env")
    p_fb.set_defaults(func=cmd_fallback_prepare)

    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
