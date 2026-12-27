# Release Signing, Packaging & M4 Public Beta Guide

This guide covers everything required to cut signed `sciget-app-v2` releases via [`.github/workflows/release.yml`](../.github/workflows/release.yml) and run the M4 side-by-side public beta alongside legacy Electron `sciget-app`.

---

## 1. One-Time GitHub Environment, Secrets & Variables Setup

Run the interactive wizard from a maintainer workstation with `gh` authenticated to `scigetorg/sciget-app-v2`:

```sh
./scripts/setup-release-secrets.sh
```

Or configure the following manually in **Settings → Environments (`release`)** and **Settings → Secrets and variables → Actions**:

### GitHub Environment (`release`)
Create an environment named **`release`** with required reviewers enabled. Both `sign-update-manifest` and `publish-release` run inside this environment so build jobs compiling third-party crates never have access to signing keys or `contents: write`.

### Required Secrets

- **`SCIGET_UPDATE_SIGNING_KEY`** is required for **all** tagged releases (including prereleases) so `latest.json` is always Ed25519-signed.
- **Apple Developer ID** and **Windows Authenticode** secrets are required for **stable** release tags (e.g. `v1.0.0`) and optional on **prerelease** tags (e.g. `v0.1.0-alpha.1`), which build unsigned OS installers with a CI warning when certificates are not configured.

| Secret | Scope | Used By | Purpose |
| --- | --- | --- | --- |
| `SCIGET_UPDATE_SIGNING_KEY` | `release` env | `sign-update-manifest` | Base64 32-byte Ed25519 seed (`cargo run -p xtask -- keygen`) |
| `APPLE_SIGNING_IDENTITY` | Repo / `release` | `package-macos` | Developer ID Application identity string |
| `APPLE_CERT_P12_B64` | Repo / `release` | `package-macos` | Base64-encoded Developer ID `.p12` certificate |
| `APPLE_CERT_P12_PASSWORD` | Repo / `release` | `package-macos` | Password for the `.p12` certificate |
| `APPLE_NOTARY_APPLE_ID` | Repo / `release` | `package-macos` | Apple ID email for `xcrun notarytool` |
| `APPLE_NOTARY_TEAM_ID` | Repo / `release` | `package-macos` | 10-character Apple Developer Team ID |
| `APPLE_NOTARY_PASSWORD` | Repo / `release` | `package-macos` | App-specific password stored in temporary keychain profile |
| `WINDOWS_SIGN_PFX_B64` | Repo / `release` | `package-windows` | Base64-encoded Authenticode `.pfx` certificate |
| `WINDOWS_SIGN_PFX_PASSWORD` | Repo / `release` | `package-windows` | Password for the `.pfx` certificate |

### Repository Variables (`vars.*`)

| Variable | Purpose |
| --- | --- |
| `SCIGET_UPDATE_PUBKEY` | Primary Base64 32-byte Ed25519 verifying key baked into release binaries at compile time |
| `SCIGET_UPDATE_PUBKEY_NEXT` | Optional rotation slot for zero-downtime key rotation |
| `SCIGET_APPLE_TEAM_ID` | Optional Apple Developer Team ID baked in at compile time to enforce macOS signing identity during in-place self-updates |
| `SCIGET_WINDOWS_PUBLISHER` | Optional Windows Authenticode publisher CN baked in at compile time to enforce signer identity during in-place self-updates |
| `SCIGET_DISABLE_ALPHA_BRIDGE` | Optional (`true`) to turn off the temporary pre-`0.1.0` stable-feed bridge before `v0.1.0` ships |
| `NDAPPX_MACOS_ARM64_URL` / `NDAPPX_MACOS_ARM64_SHA256` | Optional prebuilt override (HTTPS URL + mandatory SHA-256); when unset, `release.yml` builds `NeurodeskAppX` from the pinned `neurodesk/crumblecracker` commit |
| `NDAPPX_WINDOWS_X64_URL` / `NDAPPX_WINDOWS_X64_SHA256` | Optional prebuilt override (HTTPS URL + mandatory SHA-256); otherwise built from pinned `crumblecracker` |
| `NDAPPX_LINUX_X64_URL` / `NDAPPX_LINUX_X64_SHA256` | Optional prebuilt override (HTTPS URL + mandatory SHA-256); otherwise built from pinned `crumblecracker` |
| `NDAPPX_LINUX_ARM64_URL` / `NDAPPX_LINUX_ARM64_SHA256` | Optional prebuilt override (HTTPS URL + mandatory SHA-256); otherwise built from pinned `crumblecracker` |

> **Security invariant:** Any `NDAPPX_*_URL` without a matching `NDAPPX_*_SHA256` fails the release build immediately so unchecked binaries can never be signed or notarized.

---

## 2. Cutting a Release

1. Update `[workspace.package] version` in [`Cargo.toml`](../Cargo.toml) (e.g. `0.1.0-alpha.1` → `0.1.0-beta.1`).
2. Run a dry-run via **Actions → Release Packaging & Signed Manifest → Run workflow** (`version=<semver>`, `sequence=<integer>`) if desired.
3. Merge the version bump to `main` and push the matching annotated tag:
   ```sh
   git tag -a v0.1.0-beta.1 -m "Sciget App v2 v0.1.0-beta.1"
   git push origin v0.1.0-beta.1
   ```
4. Approve the `release` environment gate when prompted. The workflow will:
   - Validate that the tag matches `Cargo.toml` and derive a strictly monotonic commit-timestamp `sequence`.
   - Build all 7 signed manifest targets (`darwin-aarch64`, `darwin-x86_64`, `windows-x86_64`, legacy flat `linux-x86_64` / `linux-aarch64`, and unpacked in-place `linux-x86_64-zst` / `linux-aarch64-zst`) with `SCIGET_UPDATE_PUBKEY` baked in at compile time.
   - Inside-out sign & notarize macOS `Sciget.app` + `.dmg` (never using `--deep`), Authenticode-sign Windows executables + NSIS installer, and build `.deb` (with `~` pre-release version sorting and AppArmor 4.0 profile), `.rpm`, and unpacked Linux tarballs supporting `sciget-app-v2 --install-linux` / `--uninstall-linux` for managed in-place self-updates.
   - Sign and self-verify channel manifests (`xtask sign-manifest --channel stable|beta --verify-pubkey`), generate `SHA256SUMS.txt`, and attach GitHub build provenance attestations.
   - Run fail-closed publication guards (`scripts/release_feed_guard.py`) on every target rolling feed before creating the versioned GitHub Release, then publish `update-feed/latest.json` (`channel: "stable"`) and/or `update-feed-beta/latest.json` (`channel: "beta"`).
5. Update `packaging/homebrew/sciget-app-v2.rb` with the exact ARM64 & Intel DMG SHA-256 digests from `SHA256SUMS.txt` before pushing to the Homebrew tap.

### Dual Release Channels (`stable` & `beta`) and Bridge Rollout

Sciget App v2 publishes two cryptographically distinct signed update feeds:

| Channel | Rolling Feed URL | Signed `channel` Field | Prefs Anti-Rollback Key |
| --- | --- | --- | --- |
| **Stable** | `https://github.com/scigetorg/sciget-app-v2/releases/download/update-feed/latest.json` | `"stable"` | `update_sequence_v1` |
| **Beta** | `https://github.com/scigetorg/sciget-app-v2/releases/download/update-feed-beta/latest.json` | `"beta"` | `update_sequence_beta_v1` |

#### Cryptographic & Anti-Rollback Guarantees
- `channel` is covered by `rune-update`'s 10-field canonical Ed25519 signature (`app`, `artifact`, `channel`, `sequence`, `version`, `target_key`, `size`, `sha256`, ...). A `stable`-signed manifest can **never** be copied or replayed onto `update-feed-beta` (and vice versa) — clients reject both channel mismatches and tampered JSON `channel` values.
- Each channel maintains its own monotonic sequence watermark in durable `Prefs` (`update_sequence_v1` for `Stable` so existing rollback watermarks carry over, `update_sequence_beta_v1` for `Beta`). If durable storage is unavailable (memory-only prefs or failed save), update checks fail closed while still advancing the in-process watermark.
- Both `update-feed` and `update-feed-beta` pass through the same fail-closed publication guard (`scripts/release_feed_guard.py publish`) before any GitHub Release is created: HTTP 404 is the only condition that allows initial bootstrap; any non-200/404 API error, missing `latest.json` asset, channel mismatch, SemVer regression, sequence regression, or same-sequence equivocation aborts the release.
- Each rolling feed receives its own generated `SHA256SUMS.txt` matching its exact published `latest.json` bytes (while the versioned `vX.Y.Z` GitHub Release retains the full `SHA256SUMS.txt` covering all installers, archives, `latest.json`, and `latest-beta.json`).

#### Release Publication Matrix, Bridge & Hotfix Policy

| Tag Pattern | `update-feed` (`stable`) | `update-feed-beta` (`beta`) | Why |
| --- | --- | --- | --- |
| `v0.1.0-alpha.N` / `v0.1.0-beta.N` / `v0.1.0-rc.N` (bridge active) | Signed `"stable"` manifest | Signed `"beta"` manifest | Legacy `v0.1.0-alpha.1`–`alpha.5` clients hardcode `update-feed` (`"stable"`); publishing both feeds upgrades existing alpha testers seamlessly while bootstrapping `update-feed-beta` for dual-channel builds. Once `v0.1.0` ships on `update-feed`, SemVer regression guards permanently block reverting `update-feed` to a prerelease. Set repo var `SCIGET_DISABLE_ALPHA_BRIDGE=true` to end the bridge early. |
| Stable tags (`v0.1.0`, `v0.2.0`, `v1.0.0`, …) | Signed `"stable"` manifest | Signed `"beta"` manifest *(unless beta is already on a higher SemVer)* | Independently signs the same release artifacts for both channels so `Beta` users receive stable releases and are never stranded on an older prerelease. For maintenance hotfixes (e.g. `v0.1.1` when `update-feed-beta` is already on `v0.2.0-beta.1`), `update-feed-beta` is skipped so beta users remain on `0.2.0-beta.1`. Note: always cut a release tag from a fresh commit whose Unix commit timestamp (`sequence`) is strictly greater than the latest sequence on any feed it updates. |
| Post-`0.1.0` prereleases (`v0.1.1-beta.1`, `v0.2.0-alpha.1`, …) | *(untouched)* | Signed `"beta"` manifest | Automatically exits the pre-`0.1.0` bridge once `v0.1.0` ships; `Stable` clients only see stable releases. |

#### Resumable Publication & Manual Feed Recovery
- `scripts/release_feed_guard.py publish` is resumable: if a run fails after creating the versioned release `vX.Y.Z`, re-running `publish-release` verifies that `vX.Y.Z`'s existing assets and `SHA256SUMS.txt` match the bundle byte-for-byte, skips any feed whose `latest.json` already matches, retries transient `gh release upload` failures, and automatically restores the previous `latest.json` if a `--clobber` upload fails after retries.
- **Manual recovery (preserve rollback baseline — NEVER delete `update-feed` or `update-feed-beta`):** If a GitHub outage ever leaves a rolling feed missing `latest.json`, locate the **highest SemVer** versioned release for that channel (not simply the most recent release by date, because a stable maintenance hotfix such as `v0.1.1` can be published after `v0.2.0-beta.1`), download its manifest (`latest.json` for `update-feed`, or `latest-beta.json` renamed to `latest.json` for `update-feed-beta`), verify its `channel` and `sequence`, compute `sha256sum latest.json > SHA256SUMS.txt`, upload both via `gh release upload <feed-tag> latest.json SHA256SUMS.txt --clobber`, and then re-run the `publish-release` workflow job.

#### Client Defaults & Settings Migration
- `Settings.update_channel` is stored as an optional preference (`Option<UpdateChannel>`, defaulting to `None` on fresh installs and legacy `settings_v1` upgrades). When unset, the client follows the running binary's build channel (`Beta` for SemVer prereleases containing `-`, `Stable` for stable releases), so unrelated settings changes never accidentally lock an alpha tester onto `Beta` once `v0.1.0` ships.
- Users can explicitly select **Stable** or **Beta** anytime in **Settings → Updates**. Explicitly clicking a channel always persists `Some(channel)` to `Prefs` (even when clicking `Beta` on a prerelease build). Switching effective channels immediately invalidates any in-flight check or download from the previous channel, clears stale offers/downloads, and runs a fresh signed check on the newly selected feed.

### Ed25519 Key Rotation
1. Generate a replacement keypair (`cargo run -p xtask -- keygen`).
2. Set `SCIGET_UPDATE_PUBKEY_NEXT` to the new public key and ship one release signed by the old key so clients bake both keys in.
3. Swap `SCIGET_UPDATE_SIGNING_KEY` to the new private key and move the new public key into `SCIGET_UPDATE_PUBKEY`.

---

## 3. Side-by-Side M4 Public Beta Coexistence

Sciget App v2 (`org.sciget.desktop`) is completely isolated from legacy Electron `sciget-app`:

- **macOS:** Installs as `Sciget.app`; data stored in `~/Library/Application Support/org.sciget.desktop/`.
- **Windows:** Installs per-user into `%LOCALAPPDATA%\Sciget`; uninstall entry under `HKCU\...\Uninstall\org.sciget.desktop`; data stored in `%LOCALAPPDATA%\org.sciget.desktop\`.
- **Linux:** Installs `/usr/bin/sciget-app-v2`, `/usr/libexec/sciget/NeurodeskAppX`, `/usr/share/applications/org.sciget.desktop.desktop`, and `/etc/apparmor.d/sciget-app-v2`; data stored in `${XDG_DATA_HOME:-~/.local/share}/sciget-app-v2/`.
- **Legacy migration:** Users opt in via **Settings → Advanced → Import Legacy Settings…** to copy theme, backend preference, storage directory, favorites, and token-stripped recent remote URLs without modifying legacy files or Docker/TinyRange volumes.

---

## 4. M4 Cutover Gate Checklist

Do not cut over from legacy `sciget-app` until every item below is verified on real hardware:

- [ ] **macOS Apple Silicon (15+):** Signed & notarized `.dmg` launches with zero Gatekeeper warnings, boots Built-in VM via `Contents/Helpers/NeurodeskAppX`, renders Option 5A Glass desktop with a single Dock icon, opens in-app JupyterLab (`WKWebView`), and shuts down cleanly on Quit.
- [ ] **macOS Intel (x64):** Signed & notarized `.dmg` launches cleanly, clearly reports Built-in VM requires Apple Silicon, and launches Docker/Podman/Remote sessions in-app.
- [ ] **Windows x64 (WHP):** Authenticode-signed NSIS installer installs & uninstalls cleanly; Built-in VM + `WebView2` in-app JupyterLab + Option 5A Glass desktop verified.
- [ ] **Linux x64 (X11 + Wayland, Ubuntu 24.04 & Fedora):** `.deb` (with AppArmor 4.0 profile) and `.rpm` install cleanly; KVM + VirGL + in-app JupyterLab (X11 `El::native_view` and Wayland same-`app_id` companion window) verified.
- [ ] **Signed Updates:** Live client verifies `update-feed/latest.json` (`Stable`) and `update-feed-beta/latest.json` (`Beta`) against compiled-in `SCIGET_UPDATE_PUBKEY`, rejects cross-channel/tampered/rolled-back manifests, persists per-channel monotonic sequences, allows background download & SHA-256 verification during active sessions, and blocks opening release/install actions while a session is active.
- [ ] **Upstream `neurodesk/crumblecracker`:** Confirm `VMRequest.jupyter` + Option 5A `ndappx-glass-v1` concurrent mode works when both JupyterLab and Glass Desktop are opened in the same VM session.
