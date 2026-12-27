#!/usr/bin/env python3
"""Simulated dual-feed publication guard, planner, and resumable `publish` tests."""

from __future__ import annotations

import hashlib
import http.server
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

SCRIPTS_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS_DIR))

import release_feed_guard as guard  # noqa: E402

REPO = "scigetorg/sciget-app-v2"


def make_manifest(
    *,
    channel: str,
    version: str,
    sequence: int,
    sha256: str = "a" * 64,
    size: int = 12345,
    signature: str | None = "c2lnbmF0dXJlLWJ5dGVz",
    url: str | None = None,
) -> dict[str, Any]:
    target: dict[str, Any] = {
        "url": url
        or f"https://github.com/{REPO}/releases/download/v{version}/Sciget-linux-x86_64.tar.zst",
        "size": size,
        "sha256": sha256,
    }
    if signature is not None:
        target["signature"] = signature
    return {
        "schema": 1,
        "app": "sciget-app-v2",
        "artifact": "desktop",
        "channel": channel,
        "sequence": sequence,
        "release": {
            "version": version,
            "targets": {
                "linux-x86_64": target,
            },
        },
    }


def make_release_bundle(
    base_dir: Path,
    *,
    version: str,
    sequence: int,
    include_stable: bool,
    include_beta: bool,
    archive_bytes: bytes = b"fake-release-tar-zst",
    stable_sig: str = "c3RhYmxlLXNpZw==",
    beta_sig: str = "YmV0YS1zaWc=",
) -> Path:
    bundle = base_dir / f"bundle-{version}-{sequence}"
    bundle.mkdir(parents=True, exist_ok=True)
    archive = bundle / "Sciget-linux-x86_64.tar.zst"
    archive.write_bytes(archive_bytes)
    archive_sha = hashlib.sha256(archive_bytes).hexdigest()

    # Include a prerelease RPM with `~` in the filename to reproduce GitHub Releases' `~` -> `.`
    # asset-name rewriting on upload.
    if "-" in version:
        rpm_ver = version.replace("-", "~")
        (bundle / f"sciget-app-v2-{rpm_ver}-1.x86_64.rpm").write_bytes(b"fake-rpm-bytes")

    if include_stable:
        m = make_manifest(
            channel="stable",
            version=version,
            sequence=sequence,
            sha256=archive_sha,
            size=len(archive_bytes),
            signature=stable_sig,
        )
        (bundle / "latest.json").write_text(json.dumps(m, indent=2), encoding="utf-8")

    if include_beta:
        m = make_manifest(
            channel="beta",
            version=version,
            sequence=sequence,
            sha256=archive_sha,
            size=len(archive_bytes),
            signature=beta_sig,
        )
        (bundle / "latest-beta.json").write_text(json.dumps(m, indent=2), encoding="utf-8")

    lines = []
    for p in sorted(bundle.iterdir()):
        if p.is_file() and p.name != "SHA256SUMS.txt":
            lines.append(guard.compute_sha256_line(p))
    (bundle / "SHA256SUMS.txt").write_bytes("".join(lines).encode("utf-8"))
    return bundle


def verify_sha256sums_bytes(sums_bytes: bytes, assets: dict[str, bytes]) -> None:
    lines = [ln for ln in sums_bytes.decode("utf-8").splitlines() if ln.strip()]
    if not lines:
        raise AssertionError("SHA256SUMS.txt is empty")
    for line in lines:
        parts = line.split("  ", 1)
        if len(parts) != 2:
            raise AssertionError(f"Malformed SHA256SUMS line: {line!r}")
        expected_hex, filename = parts
        if filename not in assets:
            raise AssertionError(f"SHA256SUMS references missing asset {filename!r}")
        actual_hex = hashlib.sha256(assets[filename]).hexdigest()
        if actual_hex != expected_hex:
            raise AssertionError(
                f"SHA256 mismatch for {filename}: expected {expected_hex}, got {actual_hex}"
            )


class MockGitHubServer:
    """Stateful loopback HTTP server mimicking GitHub Releases API + cross-origin redirects + fake `gh`."""

    def __init__(self, tmp_dir: Path) -> None:
        self.tmp_dir = tmp_dir
        self.releases: dict[str, dict[str, Any]] = {}  # tag -> {"prerelease": bool, "assets": {name: bytes}}
        self.forced_tag_status: dict[str, tuple[int, Any]] = {}
        self.redirect_tags: set[str] = set()
        self.seen_auth_headers: list[tuple[str, str | None]] = []
        self.gh_invocations: list[list[str]] = []
        # Optional fault injection rules: list of dicts {"cmd": "create"|"upload", "tag": str, "remaining": int, "delete_first": bool, "create_empty_release": bool}
        self.faults: list[dict[str, Any]] = []
        self._lock = threading.Lock()

        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def do_GET(self) -> None:
                parent.seen_auth_headers.append((self.path, self.headers.get("Authorization")))
                if self.path.startswith(f"/repos/{REPO}/releases/tags/"):
                    tag = self.path.rsplit("/", 1)[-1]
                    with parent._lock:
                        if tag in parent.forced_tag_status:
                            status, payload = parent.forced_tag_status[tag]
                            body = json.dumps(payload).encode("utf-8")
                            self._send(status, body, "application/json")
                            return
                        rel = parent.releases.get(tag)
                        if rel is None:
                            self._send(404, json.dumps({"message": "Not Found"}).encode("utf-8"), "application/json")
                            return
                        meta = {
                            "tag_name": tag,
                            "prerelease": rel["prerelease"],
                            "assets": [
                                {
                                    "name": name,
                                    "size": len(data),
                                    "url": f"{parent.api_base}/repos/{REPO}/releases/assets/{tag}/{name}",
                                }
                                for name, data in sorted(rel["assets"].items())
                            ],
                        }
                    self._send(200, json.dumps(meta).encode("utf-8"), "application/json")
                    return

                prefix = f"/repos/{REPO}/releases/assets/"
                if self.path.startswith(prefix):
                    rest = self.path[len(prefix) :]
                    tag, _, name = rest.partition("/")
                    with parent._lock:
                        if tag in parent.redirect_tags:
                            self.send_response(302)
                            self.send_header("Location", f"{parent.blob_base}/blob/{tag}/{name}")
                            self.end_headers()
                            return
                        rel = parent.releases.get(tag)
                        data = rel["assets"].get(name) if rel else None
                    if data is None:
                        self._send(404, b"not found", "text/plain")
                    else:
                        self._send(200, data, "application/octet-stream")
                    return

                if self.path.startswith("/blob/"):
                    rest = self.path[len("/blob/") :]
                    tag, _, name = rest.partition("/")
                    with parent._lock:
                        rel = parent.releases.get(tag)
                        data = rel["assets"].get(name) if rel else None
                    if data is None:
                        self._send(404, b"not found", "text/plain")
                    else:
                        self._send(200, data, "application/octet-stream")
                    return

                self._send(404, b"not found", "text/plain")

            def do_POST(self) -> None:
                if self.path != "/_fake_gh":
                    self._send(404, b"not found", "text/plain")
                    return
                length = int(self.headers.get("Content-Length", "0"))
                payload = json.loads(self.rfile.read(length).decode("utf-8"))
                code, msg = parent._handle_fake_gh(payload["argv"])
                self._send(200, json.dumps({"code": code, "stderr": msg}).encode("utf-8"), "application/json")

            def _send(self, status: int, body: bytes, ctype: str) -> None:
                self.send_response(status)
                self.send_header("Content-Type", ctype)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self._api_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._blob_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.api_base = f"http://127.0.0.1:{self._api_server.server_address[1]}"
        self.blob_base = f"http://127.0.0.1:{self._blob_server.server_address[1]}"
        self._threads = [
            threading.Thread(target=self._api_server.serve_forever, daemon=True),
            threading.Thread(target=self._blob_server.serve_forever, daemon=True),
        ]
        for t in self._threads:
            t.start()

        self.fake_gh_path = self._write_fake_gh_shim()

    def _write_fake_gh_shim(self) -> str:
        shim = self.tmp_dir / ("fake-gh.py" if os.name == "nt" else "fake-gh")
        shim.write_text(
            f"""#!{sys.executable}
import json, sys, urllib.request
req = urllib.request.Request(
    "{self.api_base}/_fake_gh",
    data=json.dumps({{"argv": sys.argv[1:]}}).encode("utf-8"),
    headers={{"Content-Type": "application/json"}},
    method="POST",
)
with urllib.request.urlopen(req, timeout=10) as resp:
    res = json.loads(resp.read().decode("utf-8"))
if res["stderr"]:
    sys.stderr.write(res["stderr"] + "\\n")
sys.exit(int(res["code"]))
""",
            encoding="utf-8",
        )
        shim.chmod(shim.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        if os.name == "nt":
            bat = self.tmp_dir / "fake-gh.cmd"
            bat.write_text(f'@"{sys.executable}" "{shim}" %*\r\n', encoding="utf-8")
            return str(bat)
        return str(shim)

    def _consume_fault(self, cmd: str, tag: str) -> dict[str, Any] | None:
        for rule in self.faults:
            if rule["cmd"] == cmd and rule["tag"] == tag and rule["remaining"] > 0:
                rule["remaining"] -= 1
                return rule
        return None

    def _handle_fake_gh(self, argv: list[str]) -> tuple[int, str]:
        with self._lock:
            self.gh_invocations.append(list(argv))
            if len(argv) < 3 or argv[0] != "release":
                return 2, f"unsupported gh args: {argv}"
            sub = argv[1]
            tag = argv[2]
            files: list[Path] = []
            prerelease = False
            clobber = False
            i = 3
            while i < len(argv):
                tok = argv[i]
                if tok in ("--repo", "--title", "--notes"):
                    i += 2
                    continue
                if tok in ("--generate-notes", "--verify-tag"):
                    i += 1
                    continue
                if tok == "--prerelease":
                    prerelease = True
                    i += 1
                    continue
                if tok == "--clobber":
                    clobber = True
                    i += 1
                    continue
                files.append(Path(tok))
                i += 1

            fault = self._consume_fault(sub, tag)
            if sub == "create":
                if tag in self.releases:
                    return 1, f"a release with the same tag name already exists: {tag}"
                if fault is not None:
                    if fault.get("create_empty_release"):
                        self.releases[tag] = {"prerelease": prerelease, "assets": {}}
                    return 1, f"injected create failure for {tag}"
                assets = {guard.sanitize_github_asset_name(f.name): f.read_bytes() for f in files}
                self.releases[tag] = {"prerelease": prerelease, "assets": assets}
                return 0, ""

            if sub == "upload":
                rel = self.releases.get(tag)
                if rel is None:
                    return 1, f"release not found: {tag}"
                if fault is not None:
                    if fault.get("partial_latest_ok"):
                        # Simulate `latest.json` succeeding while `SHA256SUMS.txt` fails!
                        for f in files:
                            sname = guard.sanitize_github_asset_name(f.name)
                            if sname == "latest.json":
                                rel["assets"][sname] = f.read_bytes()
                            elif clobber and fault.get("delete_first"):
                                rel["assets"].pop(sname, None)
                    elif clobber and fault.get("delete_first"):
                        # Mimic real `gh release upload --clobber` deleting existing assets first!
                        for f in files:
                            rel["assets"].pop(guard.sanitize_github_asset_name(f.name), None)
                    return 1, f"injected upload failure for {tag}"
                for f in files:
                    sname = guard.sanitize_github_asset_name(f.name)
                    if sname in rel["assets"] and not clobber:
                        return 1, f"asset already exists: {sname}"
                    rel["assets"][sname] = f.read_bytes()
                return 0, ""

            return 2, f"unsupported gh release subcommand: {sub}"

    def set_feed_manifest(self, tag: str, manifest: dict[str, Any], *, redirect_to_blob: bool = False) -> None:
        raw = json.dumps(manifest).encode("utf-8")
        digest = hashlib.sha256(raw).hexdigest()
        with self._lock:
            self.releases[tag] = {
                "prerelease": True,
                "assets": {
                    "latest.json": raw,
                    "SHA256SUMS.txt": f"{digest}  latest.json\n".encode("utf-8"),
                },
            }
            if redirect_to_blob:
                self.redirect_tags.add(tag)

    def close(self) -> None:
        self._api_server.shutdown()
        self._blob_server.shutdown()
        self._api_server.server_close()
        self._blob_server.server_close()


class ReleaseFeedGuardTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self.tmp.name)
        self.srv = MockGitHubServer(self.tmp_path)

    def tearDown(self) -> None:
        self.srv.close()
        self.tmp.cleanup()

    def write_manifest(self, name: str, data: dict[str, Any]) -> Path:
        p = self.tmp_path / name
        p.write_text(json.dumps(data, indent=2), encoding="utf-8")
        return p

    def test_release_plan_matrix_and_semver_ordering(self) -> None:
        # SemVer ordering sanity
        self.assertEqual(guard.compare_semver(guard.parse_semver("0.1.0-alpha.6"), guard.parse_semver("0.1.0-alpha.5")), 1)
        self.assertEqual(guard.compare_semver(guard.parse_semver("0.1.0-alpha.10"), guard.parse_semver("0.1.0-alpha.2")), 1)
        self.assertEqual(guard.compare_semver(guard.parse_semver("0.1.0"), guard.parse_semver("0.1.0-rc.9")), 1)
        self.assertEqual(guard.compare_semver(guard.parse_semver("0.2.0-beta.1"), guard.parse_semver("0.1.1")), 1)

        # Pre-0.1.0 prerelease: bridge active -> targets BOTH stable and beta.
        p_alpha = guard.compute_release_plan("0.1.0-alpha.6")
        self.assertTrue(p_alpha.is_prerelease)
        self.assertTrue(p_alpha.alpha_bridge)
        self.assertTrue(p_alpha.publish_stable)
        self.assertTrue(p_alpha.publish_beta)

        # Pre-0.1.0 prerelease with bridge explicitly disabled -> beta ONLY.
        p_alpha_no_bridge = guard.compute_release_plan("0.1.0-rc.1", disable_alpha_bridge=True)
        self.assertTrue(p_alpha_no_bridge.is_prerelease)
        self.assertFalse(p_alpha_no_bridge.alpha_bridge)
        self.assertFalse(p_alpha_no_bridge.publish_stable)
        self.assertTrue(p_alpha_no_bridge.publish_beta)

        # Stable tag (v0.1.0 / v0.2.0 / v1.0.0) -> targets BOTH stable and beta.
        for ver in ("0.1.0", "0.2.0", "1.0.0"):
            p_stable = guard.compute_release_plan(ver)
            self.assertFalse(p_stable.is_prerelease)
            self.assertFalse(p_stable.alpha_bridge)
            self.assertTrue(p_stable.publish_stable)
            self.assertTrue(p_stable.publish_beta)

        # Post-0.1.0 prereleases automatically exit the bridge -> beta ONLY.
        for ver in ("0.1.1-alpha.1", "0.1.1-beta.1", "0.2.0-rc.1", "1.0.0-beta.2"):
            p_post = guard.compute_release_plan(ver)
            self.assertTrue(p_post.is_prerelease)
            self.assertFalse(p_post.alpha_bridge)
            self.assertFalse(p_post.publish_stable)
            self.assertTrue(p_post.publish_beta)

        with self.assertRaises(guard.GuardError):
            guard.compute_release_plan("not-a-semver")

    def test_end_to_end_publish_bridge_stable_hotfix_and_post_010_beta_with_valid_checksums(self) -> None:
        # 1. Start from live alpha.5 state: update-feed exists (with cross-origin redirect), update-feed-beta is 404.
        self.srv.set_feed_manifest(
            "update-feed",
            make_manifest(channel="stable", version="0.1.0-alpha.5", sequence=100),
            redirect_to_blob=True,
        )

        # Bridge publish v0.1.0-alpha.6 -> updates update-feed, bootstraps update-feed-beta.
        b_a6 = make_release_bundle(
            self.tmp_path, version="0.1.0-alpha.6", sequence=200, include_stable=True, include_beta=True
        )
        guard.publish_release_and_feeds(
            repo=REPO,
            version="0.1.0-alpha.6",
            is_prerelease=True,
            publish_stable=True,
            publish_beta=True,
            bundle_dir=b_a6,
            api_base=self.srv.api_base,
            token="ghs_test_secret_token",
            gh_bin=self.srv.fake_gh_path,
            retry_delay=0.0,
        )

        # Verify per-feed SHA256SUMS.txt always uses LF line endings (never CRLF on Windows).
        for tag in ("update-feed", "update-feed-beta"):
            sums_bytes = self.srv.releases[tag]["assets"]["SHA256SUMS.txt"]
            self.assertNotIn(b"\r\n", sums_bytes)
            self.assertTrue(sums_bytes.endswith(b"\n"))

        # Verify Authorization was sent to API host and stripped on cross-origin blob redirect.
        api_auth = [auth for path, auth in self.srv.seen_auth_headers if path.startswith("/repos/")]
        blob_auth = [auth for path, auth in self.srv.seen_auth_headers if path.startswith("/blob/")]
        self.assertTrue(all(a == "Bearer ghs_test_secret_token" for a in api_auth))
        self.assertEqual(blob_auth, [None])

        # Verify versioned release + BOTH rolling feeds have accurate manifests AND passing SHA256SUMS.txt!
        self.assertIn("v0.1.0-alpha.6", self.srv.releases)
        self.assertTrue(self.srv.releases["v0.1.0-alpha.6"]["prerelease"])
        for tag, expected_ch in (("update-feed", "stable"), ("update-feed-beta", "beta")):
            assets = self.srv.releases[tag]["assets"]
            manifest = json.loads(assets["latest.json"].decode("utf-8"))
            self.assertEqual(manifest["channel"], expected_ch)
            self.assertEqual(manifest["release"]["version"], "0.1.0-alpha.6")
            verify_sha256sums_bytes(assets["SHA256SUMS.txt"], assets)

        # 2. Stable v0.1.0 ships -> independently signed manifests published to BOTH feeds.
        b_010 = make_release_bundle(
            self.tmp_path,
            version="0.1.0",
            sequence=300,
            include_stable=True,
            include_beta=True,
            stable_sig="c3RhYmxlLTAxMA==",
            beta_sig="YmV0YS0wMTA=",
        )
        guard.publish_release_and_feeds(
            repo=REPO,
            version="0.1.0",
            is_prerelease=False,
            publish_stable=True,
            publish_beta=True,
            bundle_dir=b_010,
            api_base=self.srv.api_base,
            gh_bin=self.srv.fake_gh_path,
            retry_delay=0.0,
        )
        self.assertFalse(self.srv.releases["v0.1.0"]["prerelease"])
        stable_010 = json.loads(self.srv.releases["update-feed"]["assets"]["latest.json"])
        beta_010 = json.loads(self.srv.releases["update-feed-beta"]["assets"]["latest.json"])
        self.assertEqual(stable_010["channel"], "stable")
        self.assertEqual(beta_010["channel"], "beta")
        self.assertNotEqual(
            stable_010["release"]["targets"]["linux-x86_64"]["signature"],
            beta_010["release"]["targets"]["linux-x86_64"]["signature"],
        )
        verify_sha256sums_bytes(
            self.srv.releases["update-feed"]["assets"]["SHA256SUMS.txt"],
            self.srv.releases["update-feed"]["assets"],
        )
        verify_sha256sums_bytes(
            self.srv.releases["update-feed-beta"]["assets"]["SHA256SUMS.txt"],
            self.srv.releases["update-feed-beta"]["assets"],
        )

        # 3. Regression guard (P2-2): tagging v0.1.0-rc.9 AFTER v0.1.0 shipped MUST FAIL CLOSED
        #    before creating v0.1.0-rc.9 or mutating either rolling feed!
        b_rc9 = make_release_bundle(
            self.tmp_path, version="0.1.0-rc.9", sequence=350, include_stable=True, include_beta=True
        )
        with self.assertRaisesRegex(guard.GuardError, "Refusing to publish prerelease"):
            guard.publish_release_and_feeds(
                repo=REPO,
                version="0.1.0-rc.9",
                is_prerelease=True,
                publish_stable=True,
                publish_beta=True,
                bundle_dir=b_rc9,
                api_base=self.srv.api_base,
                gh_bin=self.srv.fake_gh_path,
                retry_delay=0.0,
            )
        self.assertNotIn("v0.1.0-rc.9", self.srv.releases)
        self.assertEqual(
            json.loads(self.srv.releases["update-feed"]["assets"]["latest.json"])["release"]["version"],
            "0.1.0",
        )

        # 4. Post-0.1.0 prerelease v0.2.0-beta.1 -> updates ONLY update-feed-beta (with valid SHA256SUMS.txt).
        b_020b1 = make_release_bundle(
            self.tmp_path, version="0.2.0-beta.1", sequence=400, include_stable=False, include_beta=True
        )
        guard.publish_release_and_feeds(
            repo=REPO,
            version="0.2.0-beta.1",
            is_prerelease=True,
            publish_stable=False,
            publish_beta=True,
            bundle_dir=b_020b1,
            api_base=self.srv.api_base,
            gh_bin=self.srv.fake_gh_path,
            retry_delay=0.0,
        )
        self.assertEqual(
            json.loads(self.srv.releases["update-feed"]["assets"]["latest.json"])["release"]["version"],
            "0.1.0",
        )
        beta_assets = self.srv.releases["update-feed-beta"]["assets"]
        self.assertEqual(json.loads(beta_assets["latest.json"])["release"]["version"], "0.2.0-beta.1")
        verify_sha256sums_bytes(beta_assets["SHA256SUMS.txt"], beta_assets)

        # 5. Maintenance hotfix v0.1.1 while beta is at 0.2.0-beta.1 (P2-2):
        #    Updates update-feed to 0.1.1 AND preserves 0.2.0-beta.1 on update-feed-beta!
        b_011 = make_release_bundle(
            self.tmp_path, version="0.1.1", sequence=450, include_stable=True, include_beta=True
        )
        results = guard.publish_release_and_feeds(
            repo=REPO,
            version="0.1.1",
            is_prerelease=False,
            publish_stable=True,
            publish_beta=True,
            bundle_dir=b_011,
            api_base=self.srv.api_base,
            gh_bin=self.srv.fake_gh_path,
            retry_delay=0.0,
        )
        self.assertEqual([r.action for r in results], ["upload", "skip_hotfix_behind"])
        self.assertEqual(
            json.loads(self.srv.releases["update-feed"]["assets"]["latest.json"])["release"]["version"],
            "0.1.1",
        )
        self.assertEqual(
            json.loads(self.srv.releases["update-feed-beta"]["assets"]["latest.json"])["release"]["version"],
            "0.2.0-beta.1",
        )

    def test_partial_publish_resume_retry_and_clobber_restore(self) -> None:
        # Scenario A (P1-1): Beta bootstrap fails AFTER v0.1.0-alpha.6 and update-feed succeeded.
        # Re-running publish resumes cleanly without failing on existing v0.1.0-alpha.6!
        self.srv.set_feed_manifest(
            "update-feed",
            make_manifest(channel="stable", version="0.1.0-alpha.5", sequence=100),
        )
        b_a6 = make_release_bundle(
            self.tmp_path, version="0.1.0-alpha.6", sequence=200, include_stable=True, include_beta=True
        )
        self.srv.faults.append({"cmd": "create", "tag": "update-feed-beta", "remaining": 2})

        with self.assertRaisesRegex(guard.GuardError, "Failed to publish update-feed-beta"):
            guard.publish_release_and_feeds(
                repo=REPO,
                version="0.1.0-alpha.6",
                is_prerelease=True,
                publish_stable=True,
                publish_beta=True,
                bundle_dir=b_a6,
                api_base=self.srv.api_base,
                gh_bin=self.srv.fake_gh_path,
                max_retries=2,
                retry_delay=0.0,
            )
        # v0.1.0-alpha.6 and update-feed succeeded; update-feed-beta is still absent.
        self.assertIn("v0.1.0-alpha.6", self.srv.releases)
        self.assertEqual(
            json.loads(self.srv.releases["update-feed"]["assets"]["latest.json"])["release"]["version"],
            "0.1.0-alpha.6",
        )
        self.assertNotIn("update-feed-beta", self.srv.releases)

        # Verify GitHub's `~` -> `.` sanitization happened on the prerelease RPM asset, AND resume
        # still verifies it cleanly!
        self.assertIn(
            "sciget-app-v2-0.1.0.alpha.6-1.x86_64.rpm",
            self.srv.releases["v0.1.0-alpha.6"]["assets"],
        )

        # Re-run resumes cleanly: verifies v0.1.0-alpha.6 assets (including sanitized RPM!),
        # skips unchanged update-feed, and bootstraps update-feed-beta!
        resumed = guard.publish_release_and_feeds(
            repo=REPO,
            version="0.1.0-alpha.6",
            is_prerelease=True,
            publish_stable=True,
            publish_beta=True,
            bundle_dir=b_a6,
            api_base=self.srv.api_base,
            gh_bin=self.srv.fake_gh_path,
            max_retries=2,
            retry_delay=0.0,
        )
        self.assertEqual([r.action for r in resumed], ["noop", "create"])
        self.assertIn("update-feed-beta", self.srv.releases)
        verify_sha256sums_bytes(
            self.srv.releases["update-feed-beta"]["assets"]["SHA256SUMS.txt"],
            self.srv.releases["update-feed-beta"]["assets"],
        )

        # Collision detection: two local files normalizing to the same GitHub asset name fail closed.
        collide_bundle = make_release_bundle(
            self.tmp_path / "collide",
            version="0.1.0-alpha.6",
            sequence=200,
            include_stable=True,
            include_beta=True,
        )
        (collide_bundle / "sciget-app-v2-0.1.0.alpha.6-1.x86_64.rpm").write_bytes(b"fake-rpm-bytes")
        with self.assertRaisesRegex(guard.GuardError, "collide on GitHub asset name"):
            guard.publish_release_and_feeds(
                repo=REPO,
                version="0.1.0-alpha.6",
                is_prerelease=True,
                publish_stable=True,
                publish_beta=True,
                bundle_dir=collide_bundle,
                api_base=self.srv.api_base,
                gh_bin=self.srv.fake_gh_path,
                retry_delay=0.0,
            )

        # Scenario B: Resuming with a tampered/mismatched release for an existing tag fails closed!
        orig_sums = (b_a6 / "SHA256SUMS.txt").read_bytes()
        # Size mismatch caught immediately:
        self.srv.releases["v0.1.0-alpha.6"]["assets"]["SHA256SUMS.txt"] = b"corrupted\n"
        with self.assertRaisesRegex(guard.GuardError, "size mismatch"):
            guard.publish_release_and_feeds(
                repo=REPO,
                version="0.1.0-alpha.6",
                is_prerelease=True,
                publish_stable=True,
                publish_beta=True,
                bundle_dir=b_a6,
                api_base=self.srv.api_base,
                gh_bin=self.srv.fake_gh_path,
                retry_delay=0.0,
            )
        # Same-length byte tampering caught by byte-for-byte SHA256SUMS comparison:
        flipped = bytearray(orig_sums)
        flipped[0] = ord("f") if flipped[0] != ord("f") else ord("0")
        self.srv.releases["v0.1.0-alpha.6"]["assets"]["SHA256SUMS.txt"] = bytes(flipped)
        with self.assertRaisesRegex(guard.GuardError, "SHA256SUMS.txt differs"):
            guard.publish_release_and_feeds(
                repo=REPO,
                version="0.1.0-alpha.6",
                is_prerelease=True,
                publish_stable=True,
                publish_beta=True,
                bundle_dir=b_a6,
                api_base=self.srv.api_base,
                gh_bin=self.srv.fake_gh_path,
                retry_delay=0.0,
            )
        # Restore valid sums on v0.1.0-alpha.6
        self.srv.releases["v0.1.0-alpha.6"]["assets"]["SHA256SUMS.txt"] = orig_sums

        # Scenario C (P1-1 + P3-1): Beta `--clobber` upload deletes existing asset then fails both
        # publish attempts AND the first restore attempt -> second restore attempt succeeds and
        # puts previous alpha.6 latest.json + SHA256SUMS.txt back!
        b_a7 = make_release_bundle(
            self.tmp_path, version="0.1.0-alpha.7", sequence=300, include_stable=True, include_beta=True
        )
        self.srv.faults.append(
            {"cmd": "upload", "tag": "update-feed-beta", "remaining": 3, "delete_first": True}
        )
        with self.assertRaisesRegex(guard.GuardError, "Failed to publish update-feed-beta"):
            guard.publish_release_and_feeds(
                repo=REPO,
                version="0.1.0-alpha.7",
                is_prerelease=True,
                publish_stable=True,
                publish_beta=True,
                bundle_dir=b_a7,
                api_base=self.srv.api_base,
                gh_bin=self.srv.fake_gh_path,
                max_retries=2,
                retry_delay=0.0,
            )
        # Verify previous alpha.6 beta manifest was restored on retry (NOT missing)!
        restored_assets = self.srv.releases["update-feed-beta"]["assets"]
        self.assertIn("latest.json", restored_assets)
        self.assertEqual(
            json.loads(restored_assets["latest.json"])["release"]["version"],
            "0.1.0-alpha.6",
        )
        verify_sha256sums_bytes(restored_assets["SHA256SUMS.txt"], restored_assets)

        # Scenario C2 (P3-2 + P3-3): If `latest.json` ALREADY updated while `SHA256SUMS.txt` failed,
        # restore MUST NOT roll back `latest.json` to alpha.6; then re-running repairs ONLY SHA256SUMS.txt!
        self.srv.faults.append(
            {
                "cmd": "upload",
                "tag": "update-feed-beta",
                "remaining": 2,
                "delete_first": True,
                "partial_latest_ok": True,
            }
        )
        with self.assertRaisesRegex(guard.GuardError, "Failed to publish update-feed-beta"):
            guard.publish_release_and_feeds(
                repo=REPO,
                version="0.1.0-alpha.7",
                is_prerelease=True,
                publish_stable=True,
                publish_beta=True,
                bundle_dir=b_a7,
                api_base=self.srv.api_base,
                gh_bin=self.srv.fake_gh_path,
                max_retries=2,
                retry_delay=0.0,
            )
        # Live latest.json MUST stay on alpha.7 (never rolled back!), while SHA256SUMS.txt is missing.
        partial_assets = self.srv.releases["update-feed-beta"]["assets"]
        self.assertEqual(
            json.loads(partial_assets["latest.json"])["release"]["version"],
            "0.1.0-alpha.7",
        )
        self.assertNotIn("SHA256SUMS.txt", partial_assets)

        # Re-running alpha.7 detects `repair_checksums` and repairs SHA256SUMS.txt cleanly!
        repaired = guard.publish_release_and_feeds(
            repo=REPO,
            version="0.1.0-alpha.7",
            is_prerelease=True,
            publish_stable=True,
            publish_beta=True,
            bundle_dir=b_a7,
            api_base=self.srv.api_base,
            gh_bin=self.srv.fake_gh_path,
            max_retries=2,
            retry_delay=0.0,
        )
        self.assertEqual([r.action for r in repaired], ["noop", "repair_checksums"])
        verify_sha256sums_bytes(
            self.srv.releases["update-feed-beta"]["assets"]["SHA256SUMS.txt"],
            self.srv.releases["update-feed-beta"]["assets"],
        )

        # Scenario D: Transient upload failure on attempt 1 recovers automatically on retry attempt 2!
        b_a8 = make_release_bundle(
            self.tmp_path, version="0.1.0-alpha.8", sequence=400, include_stable=True, include_beta=True
        )
        self.srv.faults.append(
            {"cmd": "upload", "tag": "update-feed-beta", "remaining": 1, "delete_first": True}
        )
        guard.publish_release_and_feeds(
            repo=REPO,
            version="0.1.0-alpha.8",
            is_prerelease=True,
            publish_stable=True,
            publish_beta=True,
            bundle_dir=b_a8,
            api_base=self.srv.api_base,
            gh_bin=self.srv.fake_gh_path,
            max_retries=3,
            retry_delay=0.0,
        )
        self.assertEqual(
            json.loads(self.srv.releases["update-feed-beta"]["assets"]["latest.json"])["release"]["version"],
            "0.1.0-alpha.8",
        )

    def test_guards_reject_rollback_equivocation_channel_spoofing_and_non_404_errors(self) -> None:
        existing_beta = make_manifest(channel="beta", version="0.1.0-alpha.6", sequence=500, sha256="b" * 64)
        self.srv.set_feed_manifest("update-feed-beta", existing_beta)

        # 1. Exact idempotent re-run at sequence 500 is allowed (noop).
        same_path = self.write_manifest("same.json", existing_beta)
        res_same = guard.preflight_feed_guard(
            repo=REPO,
            version="0.1.0-alpha.6",
            feed_tag="update-feed-beta",
            expected_channel="beta",
            manifest_path=same_path,
            api_base=self.srv.api_base,
        )
        self.assertTrue(res_same.feed_exists)
        self.assertEqual(res_same.action, "noop")

        # 2. Sequence rollback (499 < 500) fails closed.
        rollback_path = self.write_manifest(
            "rollback.json",
            make_manifest(channel="beta", version="0.1.0-alpha.7", sequence=499),
        )
        with self.assertRaisesRegex(guard.GuardError, "Refusing to regress"):
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.7",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=rollback_path,
                api_base=self.srv.api_base,
            )

        # 3. Equivocation (sequence 500, different payload sha256) fails closed.
        equiv_path = self.write_manifest(
            "equiv.json",
            make_manifest(channel="beta", version="0.1.0-alpha.6", sequence=500, sha256="c" * 64),
        )
        with self.assertRaisesRegex(guard.GuardError, "different manifest content"):
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.6",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=equiv_path,
                api_base=self.srv.api_base,
            )

        # 4. Cross-channel mismatch fails closed.
        wrong_channel_path = self.write_manifest(
            "wrong-ch.json",
            make_manifest(channel="stable", version="0.1.0-alpha.7", sequence=600),
        )
        with self.assertRaisesRegex(guard.GuardError, "channel mismatch"):
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.7",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=wrong_channel_path,
                api_base=self.srv.api_base,
            )
        with self.assertRaisesRegex(guard.GuardError, "must only publish channel"):
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.7",
                feed_tag="update-feed-beta",
                expected_channel="stable",
                manifest_path=wrong_channel_path,
                api_base=self.srv.api_base,
            )

        # 5. Unsigned candidate manifest fails closed.
        unsigned_path = self.write_manifest(
            "unsigned.json",
            make_manifest(channel="beta", version="0.1.0-alpha.7", sequence=600, signature=None),
        )
        with self.assertRaisesRegex(guard.GuardError, "missing Ed25519 signature"):
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.7",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=unsigned_path,
                api_base=self.srv.api_base,
            )

        # 6. Non-404 GitHub API errors (401, 403, 429, 500, 503) all fail closed.
        good_next = self.write_manifest(
            "good-next.json",
            make_manifest(channel="beta", version="0.1.0-alpha.7", sequence=600),
        )
        for code in (401, 403, 429, 500, 503):
            self.srv.forced_tag_status["update-feed-beta"] = (code, {"message": f"err {code}"})
            with self.assertRaisesRegex(guard.GuardError, f"HTTP {code}"):
                guard.verify_feed_guard(
                    repo=REPO,
                    version="0.1.0-alpha.7",
                    feed_tag="update-feed-beta",
                    expected_channel="beta",
                    manifest_path=good_next,
                    api_base=self.srv.api_base,
                )
        self.srv.forced_tag_status.pop("update-feed-beta", None)

        # 7. Existing release missing `latest.json` asset fails closed.
        self.srv.releases["update-feed-beta"]["assets"].pop("latest.json", None)
        with self.assertRaisesRegex(guard.GuardError, "missing 'latest.json' asset"):
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.7",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=good_next,
                api_base=self.srv.api_base,
            )

        # 8. CLI entrypoint `plan` writes expected GITHUB_OUTPUT keys.
        gh_out = self.tmp_path / "github_output.txt"
        proc = subprocess.run(
            [
                sys.executable,
                str(SCRIPTS_DIR / "release_feed_guard.py"),
                "plan",
                "--version",
                "0.1.0-alpha.6",
                "--github-output",
                str(gh_out),
            ],
            check=True,
            capture_output=True,
            text=True,
        )
        self.assertEqual(json.loads(proc.stdout)["publish_stable"], True)
        out_text = gh_out.read_text(encoding="utf-8")
        self.assertIn("is_prerelease=true\n", out_text)
        self.assertIn("alpha_bridge=true\n", out_text)
        self.assertIn("publish_stable=true\n", out_text)
        self.assertIn("publish_beta=true\n", out_text)


if __name__ == "__main__":
    unittest.main()
