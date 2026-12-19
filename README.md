# Sciget App v2

Native Rust desktop application for SciGet built with [Rune](https://github.com/anomalyco/rune) and powered by [`NeurodeskAppX --headless`](https://github.com/neurodesk/crumblecracker) alongside Docker, Podman, and Remote JupyterHub backends.

> **Status:** M4 Beta Ready — Built-in VM (`NeurodeskAppX`), Option 5A integrated Glass desktop, in-app JupyterLab (`sciget-webview`), Docker/Podman/Remote adapters, system tray & native notifications, Ed25519 signed update verification, 5-platform packaging, and nightly real-VM KVM T5 CI are all implemented on `main`.

## Features & Platform Matrix

| Platform | Built-in VM | Integrated Glass Desktop | Docker / Podman / Remote | Distribution |
| --- | --- | --- | --- | --- |
| **macOS Apple Silicon (arm64)** | Hypervisor.framework (macOS 15+) | Option 5A in-app Rune window | Yes | Signed/notarized `.dmg`, `.tar.zst`, Homebrew cask |
| **macOS Intel (x64)** | — | — | Yes | Signed/notarized `.dmg`, `.tar.zst`, Homebrew cask |
| **Windows x64** | WHP | Option 5A in-app Rune window | Yes | Authenticode-signed NSIS installer & `.zip` |
| **Linux x64** | KVM + VirGL | Option 5A in-app Rune window | Yes | `.deb` (with AppArmor 4.0 profile), `.rpm`, `.tar.zst` |
| **Linux arm64** | KVM (software) | Option 5A in-app Rune window | Yes | `.deb`, `.rpm`, `.tar.zst` |

Sciget App v2 uses application ID `org.sciget.desktop` so it installs cleanly **side-by-side** alongside the legacy Electron `sciget-app` during public beta. Existing preferences, favorites, and recent remote URLs (with tokens stripped) can be imported read-only from **Settings → Advanced → Import Legacy Settings…**.

## Workspace Architecture

Unidirectional dependency graph (`app -> adapters -> {core, ndappx}`):

- `crates/core` (`sciget-core`) — Pure domain logic (zero I/O, zero Rune): session state machine, catalog schema v1 validation, typed Docker/Podman argument builder, redacted secrets, settings model.
- `crates/ndappx` (`sciget-ndappx`) — `NeurodeskAppX --headless` OpenAPI 3.1 sidecar supervisor, readiness parser, bearer-authenticated loopback client, operation poller, shutdown ladder, and Option 5A `ndappx-glass-v1` framebuffer/input stream client.
- `crates/webview` (`sciget-webview`) — Cross-platform in-app JupyterLab window host (`El::native_view` + `wry` on macOS/Windows/Linux X11; same-`app_id` GTK/WebKitGTK window on Linux Wayland) with strict navigation guard and token stripping.
- `crates/adapters` (`sciget-adapters`) — Unified backend adapters (Built-in VM, Docker, Podman, Remote), remote catalog cache, release history fetcher, opt-in read-only legacy Electron settings import, opt-in PostHog telemetry, and Ed25519 signed update verification (`rune-update`).
- `crates/app` (`sciget-app-v2`) — Native Rune desktop UI (`org.sciget.desktop`) with system tray, native notifications, integrated Glass desktop window, in-app Jupyter window, and headless `--scene` / `--snap` / `--tree` verification.
- `crates/testkit` (`sciget-testkit`) — Dev-only `fake-ndappx` binary & in-process OpenAPI 3.1 validator, T4 full-stack harness, and `SCIGET_RUN_T5_KVM=1` real-VM KVM smoke test.
- `xtask` — Release/packaging helpers (`stage-macos-bundle`, inside-out `sign-macos-inside-out` without `--deep`, `generate-info-plist`, `keygen`, `sign-manifest`, `verify-openapi`, `snap-all`).

See [docs/architecture/plan.md](docs/architecture/plan.md) for architectural decisions and [docs/release-and-beta.md](docs/release-and-beta.md) for signing, release publishing, and M4 public beta cutover procedures.

## Local Development & Verification

### Linux system dependencies
```sh
sudo apt-get install -y libwebkit2gtk-4.1-dev libgtk-3-dev
```

### Build, lint & tests (displayless T0–T4)
```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

### Headless UI inspection & snapshots
```sh
cargo run -p sciget-app-v2 -- --scene catalog --snap /tmp/catalog.png --settle
cargo run -p sciget-app-v2 -- --scene glass-desktop --snap /tmp/glass.png --settle
cargo run -p sciget-app-v2 -- --scene catalog --tree
```

### Driving a local `NeurodeskAppX` binary
```sh
SCIGET_NDAPPX_BIN=/path/to/NeurodeskAppX cargo run -p sciget-app-v2
```

### Release secret provisioning
Run the interactive setup wizard before cutting the first signed release tag:
```sh
./scripts/setup-release-secrets.sh
```
