#!/usr/bin/env python3
"""Dual-channel signed release feed planner, fail-closed guard, and resumable publisher.

Used by `.github/workflows/release.yml` to:
1. Determine which rolling feeds (`update-feed` for `stable`, `update-feed-beta` for `beta`)
   should be signed and published for a given SemVer version, including the documented
   pre-`0.1.0` alpha bridge so existing `v0.1.0-alpha.1`–`alpha.5` clients are never stranded.
2. Validate candidate manifests and guard both rolling feeds against sequence regression,
   SemVer version regression, equivocation, channel mismatch, or transient/permission GitHub
   API errors before any release is created or mutated (allowing bootstrap ONLY on HTTP 404).
3. Publish versioned releases resumably (verifying existing assets via `SHA256SUMS.txt` on
   retry), generate accurate per-feed `SHA256SUMS.txt` files for `update-feed` and
   `update-feed-beta`, retry transient uploads, and automatically restore the previous
   `latest.json` if a `--clobber` upload fails.
"""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass
from pathlib import Path
from typing import Any

SEMVER_RE = re.compile(r"^([0-9]+)\.([0-9]+)\.([0-9]+)(?:-([0-9A-Za-z.-]+))?$")
PRE_0_1_0_BRIDGE_RE = re.compile(r"^0\.1\.0-[0-9A-Za-z.-]+$")

EXPECTED_APP_ID = "sciget-app-v2"
EXPECTED_ARTIFACT_ID = "desktop"
FEED_TAG_TO_CHANNEL = {
    "update-feed": "stable",
    "update-feed-beta": "beta",
}
FEED_TITLES = {
    "update-feed": (
        "Sciget Signed Update Feed (Stable)",
        "Rolling Ed25519-signed stable update manifest for Sciget App v2.",
    ),
    "update-feed-beta": (
        "Sciget Signed Update Feed (Beta)",
        "Rolling Ed25519-signed beta update manifest for Sciget App v2.",
    ),
}
MAX_FEED_BYTES = 1024 * 1024  # 1 MiB safety ceiling for API / manifest reads


class GuardError(RuntimeError):
    """Fail-closed publication guard violation."""


@dataclass(frozen=True)
class SemVer:
    major: int
    minor: int
    patch: int
    prerelease: tuple[str, ...]

    @property
    def is_prerelease(self) -> bool:
        return bool(self.prerelease)


def parse_semver(raw: str) -> SemVer:
    match = SEMVER_RE.match(raw)
    if not match:
        raise GuardError(f"Invalid semver release version: {raw}")
    major, minor, patch = int(match.group(1)), int(match.group(2)), int(match.group(3))
    pre_raw = match.group(4)
    if pre_raw is None:
        pre: tuple[str, ...] = ()
    else:
        parts = tuple(pre_raw.split("."))
        if any(not p for p in parts):
            raise GuardError(f"Invalid semver prerelease identifiers: {raw}")
        pre = parts
    return SemVer(major=major, minor=minor, patch=patch, prerelease=pre)


def compare_semver(a: SemVer, b: SemVer) -> int:
    """SemVer 2.0.0 precedence comparison returning -1, 0, or 1."""
    core_a = (a.major, a.minor, a.patch)
    core_b = (b.major, b.minor, b.patch)
    if core_a != core_b:
        return -1 if core_a < core_b else 1

    if not a.prerelease and not b.prerelease:
        return 0
    if not a.prerelease:
        return 1  # stable > prerelease
    if not b.prerelease:
        return -1

    for id_a, id_b in zip(a.prerelease, b.prerelease):
        if id_a == id_b:
            continue
        a_num = id_a.isdigit()
        b_num = id_b.isdigit()
        if a_num and b_num:
            return -1 if int(id_a) < int(id_b) else 1
        if a_num != b_num:
            return -1 if a_num else 1  # numeric < non-numeric per SemVer 2.0.0
        return -1 if id_a < id_b else 1

    if len(a.prerelease) != len(b.prerelease):
        return -1 if len(a.prerelease) < len(b.prerelease) else 1
    return 0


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


@dataclass(frozen=True)
class FeedPreflightResult:
    feed_tag: str
    channel: str
    feed_exists: bool
    # One of: "create", "upload", "noop", "repair_checksums", "skip_hotfix_behind"
    action: str
    prev_manifest_bytes: bytes | None = None
    reason: str = ""


def compute_release_plan(version: str, disable_alpha_bridge: bool = False) -> ReleasePlan:
    """Computes which signed update feeds to target for `version`.

    Rules:
    - Stable tags (no `-prerelease` suffix, e.g. `0.1.0`, `0.2.0`):
      Target BOTH `stable` (`update-feed`) and `beta` (`update-feed-beta`). At publish time,
      `update-feed-beta` is updated unless it already carries a strictly newer SemVer (e.g.,
      a maintenance hotfix `0.1.1` when beta is already on `0.2.0-beta.1`).
    - Pre-`0.1.0` prerelease tags (`0.1.0-*`, e.g. `0.1.0-alpha.6`, `0.1.0-beta.1`) while
      `disable_alpha_bridge` is False:
      Target BOTH `beta` (`update-feed-beta`) AND `stable` (`update-feed`) as a temporary
      bridge until `v0.1.0` stable ships (once `v0.1.0` is live on `update-feed`, the SemVer
      regression guard rejects any pre-`0.1.0` prerelease even if tagged later).
    - Post-`0.1.0` prerelease tags (e.g. `0.1.1-beta.1`, `0.2.0-alpha.1`) or any prerelease
      with `disable_alpha_bridge=True`:
      Target ONLY `beta` (`update-feed-beta`), leaving `update-feed` strictly on stable.
    """
    parsed = parse_semver(version)
    is_prerelease = parsed.is_prerelease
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
    parse_semver(version)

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
) -> str:
    """Enforces SemVer monotonicity, monotonic sequence non-regression, and anti-equivocation.

    Returns:
      - `"noop"` if `prev == curr` (exact idempotent re-run)
      - `"skip_hotfix_behind"` if publishing a stable maintenance hotfix to `update-feed-beta`
        while `update-feed-beta` is already at a strictly higher SemVer (e.g. `0.2.0-beta.1`
        when hotfixing `0.1.1`)
      - `"upload"` if advancing the feed cleanly
    """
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

    prev_rel = prev.get("release")
    curr_rel = curr.get("release")
    if not isinstance(prev_rel, dict) or not isinstance(prev_rel.get("version"), str):
        raise GuardError(f"Existing {feed_tag}/latest.json missing release.version")
    if not isinstance(curr_rel, dict) or not isinstance(curr_rel.get("version"), str):
        raise GuardError(f"Candidate {feed_tag}/latest.json missing release.version")

    prev_ver = parse_semver(prev_rel["version"])
    curr_ver = parse_semver(curr_rel["version"])
    ver_cmp = compare_semver(curr_ver, prev_ver)

    if prev == curr:
        return "noop"

    # Stable feed (`update-feed`) must never regress in SemVer or revert from a stable release
    # back to a prerelease (even if someone tags `v0.1.0-rc.9` after `v0.1.0` shipped).
    if expected_channel == "stable":
        if not prev_ver.is_prerelease and curr_ver.is_prerelease:
            raise GuardError(
                f"Refusing to publish prerelease {curr_rel['version']} to {feed_tag} "
                f"after stable release {prev_rel['version']}"
            )
        if ver_cmp < 0:
            raise GuardError(
                f"Refusing to regress {feed_tag} version from {prev_rel['version']} "
                f"to {curr_rel['version']}"
            )
    else:
        # Beta feed (`update-feed-beta`):
        # - A stable maintenance hotfix (e.g. `0.1.1`) behind a newer beta (`0.2.0-beta.1`)
        #   leaves `update-feed-beta` untouched so beta users are not regressed or stripped of
        #   `0.2.0-beta.1` updates.
        # - Any prerelease version regression on beta fails closed.
        if ver_cmp < 0:
            if not curr_ver.is_prerelease:
                return "skip_hotfix_behind"
            raise GuardError(
                f"Refusing to regress {feed_tag} prerelease version from {prev_rel['version']} "
                f"to {curr_rel['version']}"
            )

    if curr_seq < prev_seq:
        raise GuardError(
            f"Refusing to regress {feed_tag} sequence from {prev_seq} to {curr_seq}"
        )
    if curr_seq == prev_seq:
        raise GuardError(
            f"Refusing to publish different manifest content to {feed_tag} at existing sequence {curr_seq}"
        )
    if ver_cmp == 0:
        raise GuardError(
            f"Refusing to republish different manifest content for existing version "
            f"{curr_rel['version']} on {feed_tag}"
        )
    return "upload"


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
    except (urllib.error.URLError, http.client.HTTPException, TimeoutError, OSError) as err:
        reason = getattr(err, "reason", err)
        raise GuardError(f"Network error querying {url}: {reason}") from err


def sanitize_github_asset_name(name: str) -> str:
    """Matches GitHub Releases asset filename sanitization (e.g. `~` -> `.`)."""
    return re.sub(r"[^A-Za-z0-9._-]", ".", name)


def preflight_feed_guard(
    *,
    repo: str,
    version: str,
    feed_tag: str,
    expected_channel: str,
    manifest_path: Path,
    api_base: str = "https://api.github.com",
    token: str | None = None,
    allow_unsigned: bool = False,
) -> FeedPreflightResult:
    """Checks candidate manifest + live rolling feed state without mutating anything."""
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
        return FeedPreflightResult(
            feed_tag=feed_tag,
            channel=expected_channel,
            feed_exists=False,
            action="create",
            prev_manifest_bytes=None,
            reason="No existing feed release (HTTP 404); bootstrapping initial signed feed.",
        )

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

    action = compare_against_previous_manifest(
        prev,
        curr,
        feed_tag=feed_tag,
        expected_channel=expected_channel,
    )
    reason = ""
    if action == "noop":
        # Verify the rolling feed's `SHA256SUMS.txt` matches the live `latest.json`; if missing
        # or stale, repair ONLY `SHA256SUMS.txt` without clobbering `latest.json`.
        expected_sums = f"{hashlib.sha256(asset_body).hexdigest()}  latest.json\n".encode("utf-8")
        sums_asset = next(
            (a for a in assets if isinstance(a, dict) and a.get("name") == "SHA256SUMS.txt"),
            None,
        )
        sums_matches = False
        if sums_asset is not None and isinstance(sums_asset.get("url"), str):
            sums_status, sums_body = _http_get(
                sums_asset["url"],
                accept="application/octet-stream",
                token=token,
            )
            if sums_status == 200 and sums_body == expected_sums:
                sums_matches = True
        if sums_matches:
            reason = f"{feed_tag}/latest.json and SHA256SUMS.txt already match candidate manifest."
        else:
            action = "repair_checksums"
            reason = f"{feed_tag}/latest.json matches, but SHA256SUMS.txt is missing or stale; repairing."
    elif action == "skip_hotfix_behind":
        reason = (
            f"Skipping {feed_tag} because it already serves newer version "
            f"{prev['release']['version']} > {version} (maintenance hotfix policy)."
        )
    return FeedPreflightResult(
        feed_tag=feed_tag,
        channel=expected_channel,
        feed_exists=True,
        action=action,
        prev_manifest_bytes=asset_body,
        reason=reason,
    )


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
    """Backwards-compatible boolean wrapper returning whether the rolling feed already exists."""
    res = preflight_feed_guard(
        repo=repo,
        version=version,
        feed_tag=feed_tag,
        expected_channel=expected_channel,
        manifest_path=manifest_path,
        api_base=api_base,
        token=token,
        allow_unsigned=allow_unsigned,
    )
    return res.feed_exists


def compute_sha256_line(file_path: Path, display_name: str | None = None) -> str:
    digest = hashlib.sha256(file_path.read_bytes()).hexdigest()
    name = display_name or file_path.name
    return f"{digest}  {name}\n"


def _stage_feed_files(stage_dir: Path, manifest_bytes: bytes) -> tuple[Path, Path]:
    stage_dir.mkdir(parents=True, exist_ok=True)
    latest_path = stage_dir / "latest.json"
    sums_path = stage_dir / "SHA256SUMS.txt"
    latest_path.write_bytes(manifest_bytes)
    # Always write Unix LF bytes so `SHA256SUMS.txt` is identical across Linux/macOS/Windows.
    sums_path.write_bytes(compute_sha256_line(latest_path, "latest.json").encode("utf-8"))
    return latest_path, sums_path


def _run_gh(gh_bin: str, args: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run([gh_bin, *args], capture_output=True, text=True, check=False)


def _ensure_versioned_release(
    *,
    gh_bin: str,
    repo: str,
    version: str,
    is_prerelease: bool,
    bundle_dir: Path,
    api_base: str,
    token: str | None,
) -> None:
    """Creates versioned release `v{version}` or verifies existing release assets on resume."""
    tag = f"v{version}"
    bundle_files = sorted(p for p in bundle_dir.iterdir() if p.is_file())
    if not bundle_files:
        raise GuardError(f"Release bundle directory {bundle_dir} contains no files")

    local_sums_path = bundle_dir / "SHA256SUMS.txt"
    if not local_sums_path.is_file():
        raise GuardError(f"Release bundle directory {bundle_dir} missing SHA256SUMS.txt")

    api_url = f"{api_base.rstrip('/')}/repos/{repo}/releases/tags/{tag}"
    status, body = _http_get(api_url, accept="application/vnd.github+json", token=token)

    if status == 404:
        cmd = [
            "release",
            "create",
            tag,
            *(str(p) for p in bundle_files),
            "--repo",
            repo,
            "--title",
            f"Sciget {tag}",
            "--generate-notes",
            "--verify-tag",
        ]
        if is_prerelease:
            cmd.append("--prerelease")
        proc = _run_gh(gh_bin, cmd)
        if proc.returncode != 0:
            raise GuardError(
                f"gh release create {tag} failed (exit {proc.returncode}): {proc.stderr.strip()}"
            )
        return

    if status != 200:
        snippet = body.decode("utf-8", errors="replace").strip()[:300]
        raise GuardError(
            f"Failed to query versioned release {tag} (HTTP {status}); refusing to fail open: {snippet}"
        )

    # Resumable Phase 2: release already exists; verify assets & SHA256SUMS.txt match exactly.
    try:
        meta = json.loads(body.decode("utf-8"))
    except Exception as err:
        raise GuardError(f"Malformed metadata for existing release {tag}: {err}") from err

    remote_assets = {
        a["name"]: a
        for a in (meta.get("assets") or [])
        if isinstance(a, dict) and isinstance(a.get("name"), str)
    }
    seen_remote_names: dict[str, str] = {}
    for local_file in bundle_files:
        sanitized = sanitize_github_asset_name(local_file.name)
        if local_file.name in remote_assets:
            matched_name = local_file.name
        elif sanitized in remote_assets:
            matched_name = sanitized
        else:
            raise GuardError(
                f"Existing release {tag} is missing expected asset {local_file.name!r} "
                f"(sanitized: {sanitized!r}); refusing to resume with mismatched release assets"
            )
        prev_local = seen_remote_names.get(matched_name)
        if prev_local is not None:
            raise GuardError(
                f"Local assets {prev_local!r} and {local_file.name!r} collide on GitHub "
                f"asset name {matched_name!r}; refusing to resume"
            )
        seen_remote_names[matched_name] = local_file.name
        asset = remote_assets[matched_name]
        remote_size = asset.get("size")
        local_size = local_file.stat().st_size
        if isinstance(remote_size, int) and remote_size != local_size:
            raise GuardError(
                f"Existing release {tag} asset {matched_name!r} size mismatch "
                f"(remote={remote_size}, local={local_size}); refusing to resume"
            )

    remote_sums_asset = remote_assets.get("SHA256SUMS.txt")
    if not remote_sums_asset or not isinstance(remote_sums_asset.get("url"), str):
        raise GuardError(f"Existing release {tag} missing downloadable SHA256SUMS.txt")
    sums_status, remote_sums_bytes = _http_get(
        remote_sums_asset["url"],
        accept="application/octet-stream",
        token=token,
    )
    if sums_status != 200:
        raise GuardError(
            f"Failed to verify existing {tag}/SHA256SUMS.txt (HTTP {sums_status})"
        )
    if remote_sums_bytes != local_sums_path.read_bytes():
        raise GuardError(
            f"Existing release {tag}/SHA256SUMS.txt differs from local release bundle; "
            "refusing to resume"
        )
    print(f"Versioned release {tag} already exists with identical verified assets; resuming Phase 3.")


def _inspect_live_feed_state(
    *,
    repo: str,
    feed_tag: str,
    api_base: str,
    token: str | None,
    attempts: int = 3,
    retry_delay: float = 0.0,
) -> tuple[str, bytes | None, bool]:
    """Inspects live rolling feed state after an upload failure.

    Returns `(latest_state, latest_bytes, has_sums)` where `latest_state` is:
      - `"present"` with exact `latest_bytes`
      - `"missing"` when the feed release exists (HTTP 200) and has no `latest.json` asset
      - `"unreadable"` when network/API errors prevented verifying live feed state
    """
    for attempt in range(1, max(1, attempts) + 1):
        try:
            status, body = _http_get(
                f"{api_base.rstrip('/')}/repos/{repo}/releases/tags/{feed_tag}",
                accept="application/vnd.github+json",
                token=token,
            )
            if status == 200:
                meta = json.loads(body.decode("utf-8"))
                assets = meta.get("assets") if isinstance(meta, dict) else None
                if isinstance(assets, list):
                    has_sums = any(
                        isinstance(a, dict) and a.get("name") == "SHA256SUMS.txt"
                        for a in assets
                    )
                    latest_asset = next(
                        (a for a in assets if isinstance(a, dict) and a.get("name") == "latest.json"),
                        None,
                    )
                    if latest_asset is None:
                        return ("missing", None, has_sums)
                    if isinstance(latest_asset.get("url"), str):
                        asset_status, asset_body = _http_get(
                            latest_asset["url"],
                            accept="application/octet-stream",
                            token=token,
                        )
                        if asset_status == 200:
                            return ("present", asset_body, has_sums)
                        if asset_status == 404:
                            return ("missing", None, has_sums)
        except Exception:
            pass
        if attempt < attempts and retry_delay > 0:
            time.sleep(retry_delay * attempt)
    return ("unreadable", None, False)


def _publish_single_feed(
    *,
    gh_bin: str,
    repo: str,
    preflight: FeedPreflightResult,
    manifest_bytes: bytes,
    api_base: str,
    token: str | None,
    max_retries: int,
    retry_delay: float,
) -> None:
    if preflight.action in ("noop", "skip_hotfix_behind"):
        print(preflight.reason or f"Skipping {preflight.feed_tag} ({preflight.action}).")
        return

    title, notes = FEED_TITLES[preflight.feed_tag]
    attempts = max(1, max_retries)
    with tempfile.TemporaryDirectory(prefix=f"sciget-{preflight.feed_tag}-") as tmp_dir:
        tmp_path = Path(tmp_dir)
        staged_latest, staged_sums = _stage_feed_files(tmp_path / "curr", manifest_bytes)

        if preflight.action == "repair_checksums":
            last_err = ""
            for attempt in range(1, attempts + 1):
                proc = _run_gh(
                    gh_bin,
                    [
                        "release",
                        "upload",
                        preflight.feed_tag,
                        str(staged_sums),
                        "--repo",
                        repo,
                        "--clobber",
                    ],
                )
                if proc.returncode == 0:
                    print(f"Repaired {preflight.feed_tag}/SHA256SUMS.txt.")
                    return
                last_err = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
                if attempt < attempts and retry_delay > 0:
                    time.sleep(retry_delay * attempt)
            raise GuardError(
                f"Failed to repair {preflight.feed_tag}/SHA256SUMS.txt after {attempts} attempt(s): {last_err}"
            )

        feed_exists = preflight.feed_exists
        last_err = ""

        for attempt in range(1, attempts + 1):
            if feed_exists:
                proc = _run_gh(
                    gh_bin,
                    [
                        "release",
                        "upload",
                        preflight.feed_tag,
                        str(staged_latest),
                        str(staged_sums),
                        "--repo",
                        repo,
                        "--clobber",
                    ],
                )
            else:
                proc = _run_gh(
                    gh_bin,
                    [
                        "release",
                        "create",
                        preflight.feed_tag,
                        str(staged_latest),
                        str(staged_sums),
                        "--repo",
                        repo,
                        "--title",
                        title,
                        "--notes",
                        notes,
                        "--prerelease",
                    ],
                )

            if proc.returncode == 0:
                print(f"Published signed {preflight.channel} manifest to {preflight.feed_tag}/latest.json")
                return

            last_err = proc.stderr.strip() or proc.stdout.strip() or f"exit {proc.returncode}"
            # If a bootstrap `create` partially created the release before failing asset upload,
            # switch subsequent retry attempts to `upload --clobber` (ignoring transient check errors).
            if not feed_exists:
                try:
                    check_status, _ = _http_get(
                        f"{api_base.rstrip('/')}/repos/{repo}/releases/tags/{preflight.feed_tag}",
                        accept="application/vnd.github+json",
                        token=token,
                    )
                    if check_status == 200:
                        feed_exists = True
                except GuardError:
                    pass

            if attempt < attempts and retry_delay > 0:
                time.sleep(retry_delay * attempt)

        # All upload attempts failed. Inspect live feed state BEFORE restoring so we:
        # - NEVER roll back a `latest.json` that already updated to `manifest_bytes`,
        # - NEVER blindly roll back if live state is `"unreadable"` due to an ongoing outage,
        # - Restore `prev_manifest_bytes` + `SHA256SUMS.txt` when `latest.json` was deleted or
        #   corrupted, and repair `SHA256SUMS.txt` if `latest.json` stayed on `prev` without sums.
        if preflight.feed_exists and preflight.prev_manifest_bytes is not None:
            live_state, live_latest, has_sums = _inspect_live_feed_state(
                repo=repo,
                feed_tag=preflight.feed_tag,
                api_base=api_base,
                token=token,
                attempts=attempts,
                retry_delay=retry_delay,
            )
            if live_state == "unreadable":
                print(
                    f"Unable to inspect live {preflight.feed_tag} after upload failure; "
                    "skipping restore to avoid unintended sequence rollback.",
                    file=sys.stderr,
                )
            elif live_state == "present" and live_latest == manifest_bytes:
                print(
                    f"Live {preflight.feed_tag}/latest.json already reflects the new release; "
                    "skipping rollback restore to avoid sequence regression.",
                    file=sys.stderr,
                )
            elif live_state == "present" and live_latest == preflight.prev_manifest_bytes:
                if not has_sums:
                    _, backup_sums = _stage_feed_files(
                        tmp_path / "restore-sums",
                        preflight.prev_manifest_bytes,
                    )
                    for r_attempt in range(1, attempts + 1):
                        if r_attempt > 1 and retry_delay > 0:
                            time.sleep(retry_delay * r_attempt)
                        proc = _run_gh(
                            gh_bin,
                            [
                                "release",
                                "upload",
                                preflight.feed_tag,
                                str(backup_sums),
                                "--repo",
                                repo,
                                "--clobber",
                            ],
                        )
                        if proc.returncode == 0:
                            print(
                                f"Restored previous {preflight.feed_tag}/SHA256SUMS.txt.",
                                file=sys.stderr,
                            )
                            break
            else:
                backup_latest, backup_sums = _stage_feed_files(
                    tmp_path / "restore",
                    preflight.prev_manifest_bytes,
                )
                restored = False
                restore_err = ""
                for r_attempt in range(1, attempts + 1):
                    if r_attempt > 1 and retry_delay > 0:
                        time.sleep(retry_delay * r_attempt)
                    restore_proc = _run_gh(
                        gh_bin,
                        [
                            "release",
                            "upload",
                            preflight.feed_tag,
                            str(backup_latest),
                            str(backup_sums),
                            "--repo",
                            repo,
                            "--clobber",
                        ],
                    )
                    if restore_proc.returncode == 0:
                        restored = True
                        break
                    restore_err = restore_proc.stderr.strip() or f"exit {restore_proc.returncode}"
                if restored:
                    print(
                        f"Restored previous {preflight.feed_tag}/latest.json after upload failure.",
                        file=sys.stderr,
                    )
                else:
                    print(
                        f"::error::Failed to restore previous {preflight.feed_tag}/latest.json "
                        f"after {attempts} attempt(s): {restore_err}",
                        file=sys.stderr,
                    )

        raise GuardError(
            f"Failed to publish {preflight.feed_tag} after {attempts} attempt(s): {last_err}"
        )


def publish_release_and_feeds(
    *,
    repo: str,
    version: str,
    is_prerelease: bool,
    publish_stable: bool,
    publish_beta: bool,
    bundle_dir: Path,
    api_base: str = "https://api.github.com",
    token: str | None = None,
    gh_bin: str = "gh",
    allow_unsigned: bool = False,
    max_retries: int = 3,
    retry_delay: float = 2.0,
) -> list[FeedPreflightResult]:
    """Runs Phase 1 (preflight guards), Phase 2 (resumable release), and Phase 3 (rolling feeds)."""
    if not publish_stable and not publish_beta:
        raise GuardError("At least one target channel (stable or beta) must be enabled")

    targets: list[tuple[str, str, Path]] = []
    if publish_stable:
        targets.append(("update-feed", "stable", bundle_dir / "latest.json"))
    if publish_beta:
        targets.append(("update-feed-beta", "beta", bundle_dir / "latest-beta.json"))

    # Phase 1: Preflight guard ALL target feeds BEFORE creating or mutating any release.
    preflights: list[tuple[FeedPreflightResult, bytes]] = []
    for feed_tag, channel, manifest_path in targets:
        res = preflight_feed_guard(
            repo=repo,
            version=version,
            feed_tag=feed_tag,
            expected_channel=channel,
            manifest_path=manifest_path,
            api_base=api_base,
            token=token,
            allow_unsigned=allow_unsigned,
        )
        preflights.append((res, manifest_path.read_bytes()))

    # Phase 2: Create versioned GitHub Release (or verify existing assets when resuming).
    _ensure_versioned_release(
        gh_bin=gh_bin,
        repo=repo,
        version=version,
        is_prerelease=is_prerelease,
        bundle_dir=bundle_dir,
        api_base=api_base,
        token=token,
    )

    # Phase 3: Publish rolling signed channel feeds with per-feed SHA256SUMS.txt, retries,
    # and automatic restore on `--clobber` failure.
    for preflight, manifest_bytes in preflights:
        _publish_single_feed(
            gh_bin=gh_bin,
            repo=repo,
            preflight=preflight,
            manifest_bytes=manifest_bytes,
            api_base=api_base,
            token=token,
            max_retries=max_retries,
            retry_delay=retry_delay,
        )

    return [p for p, _ in preflights]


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

    p_pub = sub.add_parser("publish", help="Resumably publish versioned release and rolling feeds")
    p_pub.add_argument("--repo", required=True)
    p_pub.add_argument("--version", required=True)
    p_pub.add_argument("--is-prerelease", required=True)
    p_pub.add_argument("--publish-stable", required=True)
    p_pub.add_argument("--publish-beta", required=True)
    p_pub.add_argument("--bundle-dir", required=True)
    p_pub.add_argument("--api-base", default="https://api.github.com")
    p_pub.add_argument("--token-env", default="GH_TOKEN")
    p_pub.add_argument("--gh-bin", default=shutil.which("gh") or "gh")
    p_pub.add_argument("--allow-unsigned", action="store_true")
    p_pub.add_argument("--max-retries", type=int, default=3)
    p_pub.add_argument("--retry-delay", type=float, default=2.0)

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

        if args.cmd == "publish":
            token = os.environ.get(args.token_env) or None
            publish_release_and_feeds(
                repo=args.repo,
                version=args.version,
                is_prerelease=_parse_bool(args.is_prerelease),
                publish_stable=_parse_bool(args.publish_stable),
                publish_beta=_parse_bool(args.publish_beta),
                bundle_dir=Path(args.bundle_dir),
                api_base=args.api_base,
                token=token,
                gh_bin=args.gh_bin,
                allow_unsigned=args.allow_unsigned,
                max_retries=args.max_retries,
                retry_delay=args.retry_delay,
            )
            return 0
    except GuardError as err:
        print(f"::error::{err}", file=sys.stderr)
        return 1

    return 2


if __name__ == "__main__":
    raise SystemExit(main())
