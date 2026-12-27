#!/usr/bin/env python3
"""Simulated dual-feed publication guard & release channel planner tests."""

from __future__ import annotations

import http.server
import json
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


class MockGitHubServer:
    """In-process loopback HTTP server mimicking GitHub Releases API + cross-origin asset redirect."""

    def __init__(self) -> None:
        self.feeds: dict[str, tuple[int, Any]] = {}
        self.assets: dict[str, tuple[int, bytes]] = {}
        self.redirect_assets: dict[str, str] = {}
        self.seen_auth_headers: list[tuple[str, str | None]] = []

        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                pass

            def do_GET(self) -> None:
                parent.seen_auth_headers.append((self.path, self.headers.get("Authorization")))
                if self.path.startswith(f"/repos/{REPO}/releases/tags/"):
                    tag = self.path.rsplit("/", 1)[-1]
                    status, payload = parent.feeds.get(tag, (404, {"message": "Not Found"}))
                    body = json.dumps(payload).encode("utf-8") if not isinstance(payload, bytes) else payload
                    self.send_response(status)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                if self.path in parent.redirect_assets:
                    self.send_response(302)
                    self.send_header("Location", parent.redirect_assets[self.path])
                    self.end_headers()
                    return

                if self.path in parent.assets:
                    status, body = parent.assets[self.path]
                    self.send_response(status)
                    self.send_header("Content-Type", "application/octet-stream")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return

                self.send_response(404)
                self.end_headers()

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

    def set_feed_manifest(self, tag: str, manifest: dict[str, Any], *, redirect_to_blob: bool = False) -> None:
        asset_path = f"/repos/{REPO}/releases/assets/{tag}-latest"
        raw = json.dumps(manifest).encode("utf-8")
        if redirect_to_blob:
            blob_path = f"/blob/{tag}/latest.json"
            self.assets[blob_path] = (200, raw)
            self.redirect_assets[asset_path] = f"{self.blob_base}{blob_path}"
        else:
            self.assets[asset_path] = (200, raw)
        self.feeds[tag] = (
            200,
            {
                "tag_name": tag,
                "assets": [
                    {
                        "name": "latest.json",
                        "url": f"{self.api_base}{asset_path}",
                    }
                ],
            },
        )

    def close(self) -> None:
        self._api_server.shutdown()
        self._blob_server.shutdown()
        self._api_server.server_close()
        self._blob_server.server_close()


class ReleaseFeedGuardTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.tmp_path = Path(self.tmp.name)
        self.srv = MockGitHubServer()

    def tearDown(self) -> None:
        self.srv.close()
        self.tmp.cleanup()

    def write_manifest(self, name: str, data: dict[str, Any]) -> Path:
        p = self.tmp_path / name
        p.write_text(json.dumps(data, indent=2), encoding="utf-8")
        return p

    def test_release_plan_matrix(self) -> None:
        # Pre-0.1.0 prerelease: bridge active -> publishes BOTH stable and beta.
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

        # Stable tag (v0.1.0 / v0.2.0 / v1.0.0) -> publishes BOTH stable and beta so beta users aren't stranded.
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

    def test_simulated_pre_010_bridge_advances_stable_and_bootstraps_beta(self) -> None:
        # Simulate existing live state at v0.1.0-alpha.5: update-feed exists (HTTP 200),
        # update-feed-beta does not exist yet (HTTP 404).
        self.srv.set_feed_manifest(
            "update-feed",
            make_manifest(channel="stable", version="0.1.0-alpha.5", sequence=100),
            redirect_to_blob=True,
        )

        plan = guard.compute_release_plan("0.1.0-alpha.6")
        self.assertTrue(plan.publish_stable)
        self.assertTrue(plan.publish_beta)

        stable_manifest = self.write_manifest(
            "latest.json",
            make_manifest(channel="stable", version="0.1.0-alpha.6", sequence=200),
        )
        beta_manifest = self.write_manifest(
            "latest-beta.json",
            make_manifest(channel="beta", version="0.1.0-alpha.6", sequence=200),
        )

        stable_exists = guard.verify_feed_guard(
            repo=REPO,
            version="0.1.0-alpha.6",
            feed_tag="update-feed",
            expected_channel="stable",
            manifest_path=stable_manifest,
            api_base=self.srv.api_base,
            token="ghs_test_secret_token",
        )
        self.assertTrue(stable_exists)

        # Verify Authorization was sent to API host and stripped on cross-origin blob redirect.
        api_auth = [auth for path, auth in self.srv.seen_auth_headers if path.startswith("/repos/")]
        blob_auth = [auth for path, auth in self.srv.seen_auth_headers if path.startswith("/blob/")]
        self.assertTrue(all(a == "Bearer ghs_test_secret_token" for a in api_auth))
        self.assertEqual(blob_auth, [None])

        beta_exists = guard.verify_feed_guard(
            repo=REPO,
            version="0.1.0-alpha.6",
            feed_tag="update-feed-beta",
            expected_channel="beta",
            manifest_path=beta_manifest,
            api_base=self.srv.api_base,
            token="ghs_test_secret_token",
        )
        self.assertFalse(beta_exists)

    def test_simulated_stable_tag_publishes_both_feeds_and_post_010_prerelease_only_beta(self) -> None:
        self.srv.set_feed_manifest(
            "update-feed",
            make_manifest(channel="stable", version="0.1.0-alpha.6", sequence=200),
        )
        self.srv.set_feed_manifest(
            "update-feed-beta",
            make_manifest(channel="beta", version="0.1.0-alpha.6", sequence=200),
        )

        # Stable v0.1.0 publishes independently signed manifests to both feeds.
        plan_stable = guard.compute_release_plan("0.1.0")
        self.assertTrue(plan_stable.publish_stable)
        self.assertTrue(plan_stable.publish_beta)

        m_stable = self.write_manifest(
            "v010-stable.json",
            make_manifest(channel="stable", version="0.1.0", sequence=300, signature="c3RhYmxlLXNpZw=="),
        )
        m_beta = self.write_manifest(
            "v010-beta.json",
            make_manifest(channel="beta", version="0.1.0", sequence=300, signature="YmV0YS1zaWc="),
        )
        self.assertTrue(
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0",
                feed_tag="update-feed",
                expected_channel="stable",
                manifest_path=m_stable,
                api_base=self.srv.api_base,
            )
        )
        self.assertTrue(
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=m_beta,
                api_base=self.srv.api_base,
            )
        )

        # Update mock feeds to v0.1.0, then verify post-0.1.0 prerelease touches beta ONLY.
        self.srv.set_feed_manifest("update-feed", json.loads(m_stable.read_text()))
        self.srv.set_feed_manifest("update-feed-beta", json.loads(m_beta.read_text()))

        plan_next_beta = guard.compute_release_plan("0.2.0-beta.1")
        self.assertFalse(plan_next_beta.publish_stable)
        self.assertTrue(plan_next_beta.publish_beta)
        m_next_beta = self.write_manifest(
            "v020-beta1.json",
            make_manifest(channel="beta", version="0.2.0-beta.1", sequence=400),
        )
        self.assertTrue(
            guard.verify_feed_guard(
                repo=REPO,
                version="0.2.0-beta.1",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=m_next_beta,
                api_base=self.srv.api_base,
            )
        )

    def test_guards_reject_rollback_equivocation_channel_spoofing_and_non_404_errors(self) -> None:
        existing_beta = make_manifest(channel="beta", version="0.1.0-alpha.6", sequence=500, sha256="b" * 64)
        self.srv.set_feed_manifest("update-feed-beta", existing_beta)

        # 1. Exact idempotent re-run at sequence 500 is allowed.
        same_path = self.write_manifest("same.json", existing_beta)
        self.assertTrue(
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.6",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=same_path,
                api_base=self.srv.api_base,
            )
        )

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

        # 4. Cross-channel mismatch fails closed (stable manifest cannot target update-feed-beta).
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
            self.srv.feeds["update-feed-beta"] = (code, {"message": f"err {code}"})
            with self.assertRaisesRegex(guard.GuardError, f"HTTP {code}"):
                guard.verify_feed_guard(
                    repo=REPO,
                    version="0.1.0-alpha.7",
                    feed_tag="update-feed-beta",
                    expected_channel="beta",
                    manifest_path=good_next,
                    api_base=self.srv.api_base,
                )

        # 7. Existing release missing `latest.json` asset fails closed.
        self.srv.feeds["update-feed-beta"] = (200, {"tag_name": "update-feed-beta", "assets": []})
        with self.assertRaisesRegex(guard.GuardError, "missing 'latest.json' asset"):
            guard.verify_feed_guard(
                repo=REPO,
                version="0.1.0-alpha.7",
                feed_tag="update-feed-beta",
                expected_channel="beta",
                manifest_path=good_next,
                api_base=self.srv.api_base,
            )

        # 8. CLI entrypoint writes expected GITHUB_OUTPUT keys.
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
