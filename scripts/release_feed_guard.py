#!/usr/bin/env python3
"""Dual-channel signed release feed planner and fail-closed publication guard.

Used by `.github/workflows/release.yml` to:
1. Determine which rolling feeds (`update-feed` for `stable`, `update-feed-beta` for `beta`)
   should be signed and published for a given SemVer version, including the documented
   pre-`0.1.0` alpha bridge so existing `v0.1.0-alpha.1`–`alpha.5` clients are never stranded.
2. Validate candidate manifests and guard both rolling feeds against sequence regression,
   equivocation, channel mismatch, or transient/permission GitHub API errors before any
   release is created or mutated (allowing bootstrap ONLY on HTTP 404).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$")
PRE_0_1_0_BRIDGE_RE = re.compile(r"^0\.1\.0-[0-9A-Za-z.-]+$")

EXPECTED_APP_ID = "sciget-app-v2"
EXPECTED_ARTIFACT_ID = "desktop"
FEED_TAG_TO_CHANNEL = {
    "update-feed": "stable",
    "update-feed-beta": "beta",
}
MAX_FEED_BYTES = 1024 * 1024  # 1 MiB safety ceiling for API / manifest reads


class GuardError(RuntimeError):
    """Fail-closed publication guard violation."""


@dataclass(frozen=True)
class ReleasePlan:
    version: str
    is_prerelease: bool
    alpha_bridge: bool
    publish_stable: bool
    publish_beta: bool

    def to_dict(self) -> dict[str, Any]:
        return {
            "version": self.version,
            "is_prerelease": self.is_prerelease,
            "alpha_bridge": self.alpha_bridge,
            "publish_stable": self.publish_stable,
            "publish_beta": self.publish_beta,
        }


def compute_release_plan(version: str, disable_alpha_bridge: bool = False) -> ReleasePlan:
    """Computes which signed update feeds to publish for `version`.

    Rules:
    - Stable tags (no `-prerelease` suffix, e.g. `0.1.0`, `0.2.0`):
      Publish BOTH `stable` (`update-feed`) and `beta` (`update-feed-beta`) so beta users
      upgrade seamlessly to stable releases and are never stranded.
    - Pre-`0.1.0` prerelease tags (`0.1.0-*`, e.g. `0.1.0-alpha.6`, `0.1.0-beta.1`) while
      `disable_alpha_bridge` is False:
      Publish BOTH `beta` (`update-feed-beta`) AND `stable` (`update-feed`) as a temporary
      bridge so legacy `v0.1.0-alpha.1`–`alpha.5` clients (which hardcode `update-feed` +
      `channel: "stable"`) receive dual-channel builds until `v0.1.0` stable ships.
    - Post-`0.1.0` prerelease tags (e.g. `0.1.1-beta.1`, `0.2.0-alpha.1`) or any prerelease
      with `disable_alpha_bridge=True`:
      Publish ONLY `beta` (`update-feed-beta`), leaving `update-feed` strictly on stable.
    """
    if not SEMVER_RE.match(version):
        raise GuardError(f"Invalid semver release version: {version}")

    is_prerelease = "-" in version
    alpha_bridge = bool(
        is_prerelease and PRE_0_1_0_BRIDGE_RE.match(version) and not disable_alpha_bridge
    )
    publish_stable = (not is_prerelease) or alpha_bridge
    publish_beta = True
    return ReleasePlan(
        version=version,
        is_prerelease=is_prerelease,
        alpha_bridge=alpha_bridge,
        publish_stable=publish_stable,
        publish_beta=publish_beta,
    )


def _is_strict_positive_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool) and value >= 1


def validate_candidate_manifest(
    manifest: Any,
    *,
    repo: str,
    version: str,
    expected_channel: str,
    allow_unsigned: bool = False,
) -> int:
    """Validates candidate manifest invariants and returns its monotonic sequence."""
    if not isinstance(manifest, dict):
        raise GuardError("Candidate manifest must be a JSON object")

    schema = manifest.get("schema")
    if isinstance(schema, bool) or schema != 1:
        raise GuardError(f"Unsupported candidate manifest schema: {schema!r}")

    if manifest.get("app") != EXPECTED_APP_ID or manifest.get("artifact") != EXPECTED_ARTIFACT_ID:
        raise GuardError(
            f"Candidate manifest identity mismatch: {manifest.get('app')!r}/{manifest.get('artifact')!r}"
        )

    channel = manifest.get("channel")
    if channel != expected_channel:
        raise GuardError(
            f"Candidate manifest channel mismatch: got {channel!r}, expected {expected_channel!r}"
        )

    seq = manifest.get("sequence")
    if not _is_strict_positive_int(seq):
        raise GuardError(f"Candidate manifest has invalid sequence: {seq!r}")

    release = manifest.get("release")
    if not isinstance(release, dict):
        raise GuardError("Candidate manifest missing 'release' object")
    if release.get("version") != version:
        raise GuardError(
            f"Candidate manifest version mismatch: got {release.get('version')!r}, expected {version!r}"
        )

    targets = release.get("targets")
    if not isinstance(targets, dict) or not targets:
        raise GuardError("Candidate manifest has no target entries")

    expected_prefix = f"https://github.com/{repo}/releases/download/v{version}/"
    for target_key, target in targets.items():
        if not isinstance(target, dict):
            raise GuardError(f"Candidate target {target_key!r} is not an object")
        url = target.get("url")
        if not isinstance(url, str) or not url.startswith(expected_prefix):
            raise GuardError(
                f"Candidate target {target_key!r} url {url!r} does not start with {expected_prefix!r}"
            )
        size = target.get("size")
        if not _is_strict_positive_int(size):
            raise GuardError(f"Candidate target {target_key!r} has invalid size {size!r}")
        sha256 = target.get("sha256")
        if not isinstance(sha256, str) or len(sha256) < 64:
            raise GuardError(f"Candidate target {target_key!r} missing valid sha256")
        if not allow_unsigned:
            sig = target.get("signature")
            if not isinstance(sig, str) or not sig.strip():
                raise GuardError(f"Candidate target {target_key!r} missing Ed25519 signature")

    return seq


def compare_against_previous_manifest(
    prev: Any,
    curr: dict[str, Any],
    *,
    feed_tag: str,
    expected_channel: str,
) -> None:
    """Enforces monotonic sequence non-regression and anti-equivocation for `feed_tag`."""
    if not isinstance(prev, dict):
        raise GuardError(f"Existing {feed_tag}/latest.json is not a JSON object")

    prev_channel = prev.get("channel")
    if prev_channel != expected_channel:
        raise GuardError(
            f"Existing {feed_tag}/latest.json has unexpected channel {prev_channel!r} "
            f"(expected {expected_channel!r})"
        )

    prev_seq = prev.get("sequence")
    curr_seq = curr.get("sequence")
    if not _is_strict_positive_int(prev_seq) or not _is_strict_positive_int(curr_seq):
        raise GuardError(
            f"Invalid sequence numbers on {feed_tag}: prev={prev_seq!r}, curr={curr_seq!r}"
        )

    if curr_seq < prev_seq:
        raise GuardError(
            f"Refusing to regress {feed_tag} sequence from {prev_seq} to {curr_seq}"
        )
    if curr_seq == prev_seq and prev != curr:
        raise GuardError(
            f"Refusing to publish different manifest content to {feed_tag} at existing sequence {curr_seq}"
        )


class SafeAuthRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Strips Authorization across origins and refuses HTTPS->HTTP downgrades."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        old_parsed = urllib.parse.urlparse(req.full_url)
        new_parsed = urllib.parse.urlparse(newurl)
        if old_parsed.scheme == "https" and new_parsed.scheme != "https":
            raise GuardError(f"Refusing insecure redirect from HTTPS to {newurl}")
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is not None and (
            old_parsed.scheme != new_parsed.scheme or old_parsed.netloc != new_parsed.netloc
        ):
            redirected.remove_header("Authorization")
            redirected.headers.pop("Authorization", None)
            redirected.unredirected_hdrs.pop("Authorization", None)
        return redirected


def _build_opener() -> urllib.request.OpenerDirector:
    return urllib.request.build_opener(SafeAuthRedirectHandler())


def _read_bounded(resp: Any) -> bytes:
    data = resp.read(MAX_FEED_BYTES + 1)
    if len(data) > MAX_FEED_BYTES:
        raise GuardError(f"Remote response exceeded {MAX_FEED_BYTES} bytes")
    return data


def _http_get(url: str, *, accept: str, token: str | None, timeout: float = 15.0) -> tuple[int, bytes]:
    headers = {
        "Accept": accept,
        "User-Agent": "sciget-release-feed-guard/1",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    if token:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(url, headers=headers, method="GET")
    opener = _build_opener()
    try:
        with opener.open(req, timeout=timeout) as resp:
            return int(resp.status), _read_bounded(resp)
    except urllib.error.HTTPError as err:
        body = b""
        try:
            body = err.read(4096)
        except Exception:
            pass
        return int(err.code), body
    except urllib.error.URLError as err:
        raise GuardError(f"Network error querying {url}: {err.reason}") from err


def verify_feed_guard(
    *,
    repo: str,
    version: str,
    feed_tag: str,
    expected_channel: str,
    manifest_path: Path,
    api_base: str = "https://api.github.com",
    token: str | None = None,
    allow_unsigned: bool = False,
) -> bool:
    """Checks candidate manifest + live rolling feed state.

    Returns `True` if the rolling feed release already exists (use upload --clobber),
    or `False` ONLY when the GitHub API explicitly returns HTTP 404 (bootstrap allowed).
    Raises `GuardError` (fail-closed) on any validation, rollback, equivocation, or API error.
    """
    mapped_channel = FEED_TAG_TO_CHANNEL.get(feed_tag)
    if mapped_channel is None:
        raise GuardError(f"Unsupported feed tag {feed_tag!r}")
    if mapped_channel != expected_channel:
        raise GuardError(
            f"Feed tag {feed_tag!r} must only publish channel {mapped_channel!r}, not {expected_channel!r}"
        )

    try:
        curr = json.loads(manifest_path.read_text(encoding="utf-8"))
    except Exception as err:
        raise GuardError(f"Failed to read candidate manifest {manifest_path}: {err}") from err

    validate_candidate_manifest(
        curr,
        repo=repo,
        version=version,
        expected_channel=expected_channel,
        allow_unsigned=allow_unsigned,
    )

    api_url = f"{api_base.rstrip('/')}/repos/{repo}/releases/tags/{feed_tag}"
    status, body = _http_get(api_url, accept="application/vnd.github+json", token=token)

    if status == 404:
        return False

    if status != 200:
        snippet = body.decode("utf-8", errors="replace").strip()[:300]
        raise GuardError(
            f"Failed to query existing {feed_tag} release (HTTP {status}); refusing to fail open: {snippet}"
        )

    try:
        meta = json.loads(body.decode("utf-8"))
    except Exception as err:
        raise GuardError(f"Malformed GitHub release metadata for {feed_tag}: {err}") from err

    assets = meta.get("assets") if isinstance(meta, dict) else None
    if not isinstance(assets, list):
        raise GuardError(f"Release metadata for {feed_tag} missing assets list")

    latest_asset = next(
        (a for a in assets if isinstance(a, dict) and a.get("name") == "latest.json"),
        None,
    )
    if latest_asset is None:
        raise GuardError(
            f"Existing {feed_tag} release is missing 'latest.json' asset; refusing to fail open"
        )

    asset_url = latest_asset.get("url")
    if not isinstance(asset_url, str) or not asset_url:
        raise GuardError(f"Existing {feed_tag} 'latest.json' asset missing API download url")

    asset_status, asset_body = _http_get(
        asset_url,
        accept="application/octet-stream",
        token=token,
    )
    if asset_status != 200:
        raise GuardError(
            f"Failed to download existing {feed_tag}/latest.json (HTTP {asset_status}); refusing to fail open"
        )

    try:
        prev = json.loads(asset_body.decode("utf-8"))
    except Exception as err:
        raise GuardError(f"Existing {feed_tag}/latest.json is not valid JSON: {err}") from err

    compare_against_previous_manifest(
        prev,
        curr,
        feed_tag=feed_tag,
        expected_channel=expected_channel,
    )
    return True


def _parse_bool(raw: str) -> bool:
    return raw.strip().lower() in {"1", "true", "yes", "on"}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Sciget dual-channel release feed planner & guard")
    sub = parser.add_subparsers(dest="cmd", required=True)

    p_plan = sub.add_parser("plan", help="Resolve release channel publication plan")
    p_plan.add_argument("--version", required=True)
    p_plan.add_argument("--disable-alpha-bridge", default="false")
    p_plan.add_argument("--github-output", default="")

    p_guard = sub.add_parser("verify-guard", help="Fail-closed preflight guard for a rolling feed")
    p_guard.add_argument("--repo", required=True)
    p_guard.add_argument("--version", required=True)
    p_guard.add_argument("--feed-tag", required=True)
    p_guard.add_argument("--expected-channel", required=True)
    p_guard.add_argument("--manifest", required=True)
    p_guard.add_argument("--api-base", default="https://api.github.com")
    p_guard.add_argument("--token-env", default="GH_TOKEN")
    p_guard.add_argument("--allow-unsigned", action="store_true")

    args = parser.parse_args(argv)
    try:
        if args.cmd == "plan":
            plan = compute_release_plan(
                args.version,
                disable_alpha_bridge=_parse_bool(args.disable_alpha_bridge),
            )
            if args.github_output:
                with open(args.github_output, "a", encoding="utf-8") as fh:
                    fh.write(f"is_prerelease={'true' if plan.is_prerelease else 'false'}\n")
                    fh.write(f"alpha_bridge={'true' if plan.alpha_bridge else 'false'}\n")
                    fh.write(f"publish_stable={'true' if plan.publish_stable else 'false'}\n")
                    fh.write(f"publish_beta={'true' if plan.publish_beta else 'false'}\n")
            print(json.dumps(plan.to_dict()))
            return 0

        if args.cmd == "verify-guard":
            token = os.environ.get(args.token_env) or None
            feed_exists = verify_feed_guard(
                repo=args.repo,
                version=args.version,
                feed_tag=args.feed_tag,
                expected_channel=args.expected_channel,
                manifest_path=Path(args.manifest),
                api_base=args.api_base,
                token=token,
                allow_unsigned=args.allow_unsigned,
            )
            print("true" if feed_exists else "false")
            return 0
    except GuardError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1

    return 2


if __name__ == "__main__":
    raise SystemExit(main())
