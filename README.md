# Sciget App v2

Native Rust desktop application for SciGet built with [Rune](https://github.com/anomalyco/rune) and powered by [`NeurodeskAppX --headless`](https://github.com/neurodesk/crumblecracker) alongside Docker, Podman, and Remote JupyterHub backends.

> **Status:** M0 — Foundation, protocol crates, headless Rune UI/testing harness, and platform spikes.

## Architecture

- `crates/core` (`sciget-core`) — Pure domain logic (zero I/O, zero Rune): session state machine, catalog schema v1 validation, typed Docker/Podman argument builder, redacted secrets, settings model.
- `crates/ndappx` (`sciget-ndappx`) — `NeurodeskAppX --headless` OpenAPI 3.1 sidecar supervisor, readiness parser, bearer-authenticated loopback client, operation poller, shutdown ladder, and Option 5A embedded Glass framebuffer bridge contract.
- `crates/webview` (`sciget-webview`) — Cross-platform in-app JupyterLab window host (`El::native_view` + `wry` on macOS/Windows/Linux X11; same-`app_id` WebKitGTK window on Linux Wayland).
- `crates/adapters` (`sciget-adapters`) — Unified `Backend` trait over Built-in VM, Docker, Podman, and Remote; catalog cache; settings persistence & opt-in Electron import; opt-in PostHog telemetry.
- `crates/app` (`sciget-app-v2`) — Native Rune desktop UI (`org.sciget.desktop`) with headless `--scene`, `--snap`, `--tree`, and `--script` verification.
- `crates/testkit` (`sciget-testkit`) — Dev-only fake `ndappx` loopback server, scripted backend, and recorded operation fixtures.
- `xtask` — Release/packaging helpers, inside-out macOS signing, snapshot checks, and coverage ledgers.

See [docs/architecture/plan.md](docs/architecture/plan.md) for the full design and milestone plan.

## Quick Checks

```sh
cargo test --workspace
cargo run -p sciget-app-v2 -- --scene catalog --snap /tmp/catalog.png --settle
cargo run -p sciget-app-v2 -- --scene catalog --tree
```
