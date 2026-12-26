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
   - Build all 5 targets (`darwin-aarch64`, `darwin-x86_64`, `windows-x86_64`, `linux-x86_64`, `linux-aarch64`) with `SCIGET_UPDATE_PUBKEY` baked in at compile time.
   - Inside-out sign & notarize macOS `Sciget.app` + `.dmg` (never using `--deep`), Authenticode-sign Windows executables + NSIS installer, and build `.deb` (with `~` pre-release version sorting and AppArmor 4.0 profile) + `.rpm`.
   - Sign and self-verify `latest.json` (`xtask sign-manifest --verify-pubkey`), generate `SHA256SUMS.txt`, and attach GitHub build provenance attestations.
   - Publish the GitHub Release and update the rolling `update-feed` release (`https://github.com/scigetorg/sciget-app-v2/releases/download/update-feed/latest.json`).
5. Update `packaging/homebrew/sciget-app-v2.rb` with the exact ARM64 & Intel DMG SHA-256 digests from `SHA256SUMS.txt` before pushing to the Homebrew tap.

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
- [ ] **Signed Updates:** Live client verifies `update-feed/latest.json` against compiled-in `SCIGET_UPDATE_PUBKEY`, rejects tampered/rolled-back manifests, allows background download & SHA-256 verification during active sessions, and blocks opening release/install actions while a session is active.
- [ ] **Upstream `neurodesk/crumblecracker`:** Confirm `VMRequest.jupyter` + Option 5A `ndappx-glass-v1` concurrent mode works when both JupyterLab and Glass Desktop are opened in the same VM session.
