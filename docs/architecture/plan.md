# `sciget-app-v2` (Rune Rewrite) — Updated Architecture & Implementation Plan

> [!IMPORTANT]
> **Updated with your 7 design decisions:**
> 1. New repo: **`scigetorg/sciget-app-v2`** (`sciget-app` remains completely untouched).
> 2. **JupyterLab runs in an in-app window** (not the system browser).
> 3. **Built-in VM (`NeurodeskAppX --headless`) + Docker + Podman** (plus Remote).
> 4. **Catalog VM gating** via `ndappx.image` / VM-compatibility metadata in `scigetorg/apps-catalog`.
> 5. **Fully integrated single-app UX** — no second Dock icon or disconnected helper window on macOS.
> 6. Bundled `NeurodeskAppX`, full platform installers (including RPM & NSIS outside `rune bundle`), and `rune-update`.
> 7. Opt-in read-only import of Electron settings/favorites/recents; no automatic Docker/TinyRange volume migration.

---

## 1. High-Level Architecture

`sciget-app-v2` is a new native Rust desktop app built with **Rune** (`anomalyco/rune@edbb84be`, pinned) and **`NeurodeskAppX --headless`** (`neurodesk/crumblecracker@348ca929`, bundled sidecar).

```mermaid
flowchart LR
    subgraph App["sciget-app-v2 (Single Native App — org.sciget.desktop)"]
        Launcher["Launcher / Catalog Window\n(Rune + rune-kit)"]
        JupWin["In-App Jupyter Window\n(macOS/Win/X11: Rune + El::native_view + wry\nLinux Wayland: same-app-id WebKitGTK window)"]
        DeskWin["Integrated Desktop Window\n(Glass Surface in Rune OR Accessory-mode Glass)"]
        Core["sciget-core\n(Pure Session Reducer, Catalog Validator, Launch Specs)"]
        Adapters["sciget-adapters\n(BuiltinVm, Docker, Podman, Remote, Prefs, Telemetry)"]
        AppXClient["sciget-ndappx\n(Child Supervisor, Bearer Auth, Poller)"]
        Launcher <--> Core
        JupWin <--> Core
        DeskWin <--> Core
        Core <--> Adapters
        Adapters --> AppXClient
    end

    AppXClient -- "Loopback HTTP + Bearer Token\n(OpenAPI v1, stdin EOF)" --> AppX["NeurodeskAppX --headless\n(Bundled Go Sidecar)"]
    AppX -- "Authenticated loopback :port" --> JupWin
    AppX -- "Guest framebuffer + input\n(or Accessory Glass)" --> DeskWin
    Adapters -- "Typed Command argv" --> Containers["Docker / Podman"]
    Containers --> JupWin
    Adapters -- "HTTPS + Auth" --> Remote["Remote JupyterHub / Sciget"]
    Remote --> JupWin
```

---

## 2. Deep Dive on the Two Major Architecture Additions

### A. In-App JupyterLab Window (Decision #2)

Verified directly from `anomalyco/rune@edbb84be` source (`crates/rune-shell/src/native_view/`):
- **macOS (`WKWebView`):** `El::native_view(&NativeView)` exposes `HasWindowHandle` (`NSView`) with `CATransaction` frame sync, automatic bounds/clipping, modal hiding, Tab focus handoff, and `rune-a11y`. We open a dedicated Rune `App::shared_window` with our native Sciget toolbar (Open Desktop, Stop, Reload, Diagnostics, Copy URL) and embed `wry::WebViewBuilder::build_as_child(&native_view)` below it.
- **Windows (`WebView2`):** `El::native_view(&NativeView)` exposes `HasWindowHandle` (`HWND`) with `WS_CLIPCHILDREN` and DirectComposition handover explicitly engineered for WebView2/DXGI. Same `App::shared_window` + `wry::build_as_child(&native_view)`.
- **Linux X11 (`WebKitGTK`):** `El::native_view` exposes an X11 `HasWindowHandle` where `wry::build_as_child(&native_view)` attaches directly.
- **Linux Wayland (`WebKitGTK` constraint):** Rune's Wayland `wl_subsurface` (`crates/rune-shell/src/native_view/linux/mod.rs`) explicitly cannot host GTK/WebKitGTK because GTK opens its own private `wl_display` connection.
  - **Solution:** On Linux Wayland, open a dedicated **app-owned `wry`/GTK window** sharing the exact same `application_id` (`org.sciget.desktop`) so GNOME/KDE compositors group it under the single Sciget taskbar icon, with a matching native header bar (Open Desktop, Stop, Reload, Diagnostics). No exotic WPE WebKit distro dependency required.

**Benefits of keeping Jupyter in-app:**
- **Zero token leakage to external browser history/URL bars:** Matches `docs/headless.md`'s security model ("load its URL in the owning app session"). The Jupyter token can be exchanged via loopback redirect/cookie inside the app-owned webview session without exposing it to the OS URL handler.
- **Preserves key `sciget-app` UX:** Navigation guard (external links open in the system browser via `Tx::open_url`, same-origin stays in-app), `Cmd/Ctrl+W` protection, isolated remote-server sessions (ephemeral vs. persisted partitions), and custom context menu / reload / DevTools (dev builds).
- **Webview parity items to test in M0:** PDF rendering inside JupyterLab (`object`/blob iframe), WebSocket reliability (terminals & kernels), file upload/download dialogs inside `WKWebView` / `WebView2` / `WebKitGTK`, and dark/light theme sync.

---

### B. Tightly Integrated Glass Desktop — No Second Dock Icon (Decision #5)

Verified directly from `neurodesk/crumblecracker@348ca929` and `tinyrange/gowin@3f02e7d4`:
- Today, `NeurodeskAppX --headless` opens its own `gowin` window in the child process, `gowin/window/window_darwin.go#L487-L496` forces `NSApplicationActivationPolicyRegular` (creating a second macOS Dock icon), and `headless_window_other.go` disables `glass_focus` outside Windows.
- Because `neurodesk/crumblecracker` is our own repo, we have **two clean integration designs** (we pick the winner after a short M0 spike):

| Option | How it works | Pros | Cons / Effort |
| --- | --- | --- | --- |
| **Option 5A (Recommended): Render Glass directly inside a Rune window** | Extend `NeurodeskAppX --headless` with an embedded-display transport: shared-memory BGRA framebuffer (`shm`/`IOSurface`/file mapping — CrumbleCracker already produces BGRA frames for both software and VirGL readback in `display.go`) + Unix/loopback control socket for dirty-rect frames, keyboard/mouse/cursor, resize, and clipboard. Rune draws the texture directly in a native Rune window/tab! | **True single-process UI:** 1 app, 1 Dock icon, 1 menu bar, 1 Cmd+Tab entry across macOS/Win/Linux. `NeurodeskAppX` never touches AppKit/Win32/X11 GUI threads at all. Enables **Desktop + JupyterLab tabs** in one window and makes Glass testable via Rune's `--snap`! | Moderate upstream PR to `neurodesk/crumblecracker` (framebuffer + input/clipboard stream protocol) + Rust canvas input/clipboard client in `sciget-ndappx`. |
| **Option 5B (Faster fallback): Headless Accessory-mode `gowin` + `glass_focus`** | Small PR (~80–120 LOC) to `neurodesk/crumblecracker` + `gowin`: use `NSApplicationActivationPolicyAccessory` on macOS when `--headless` (eliminates second Dock icon), implement macOS/Linux `glass_focus` (`focus_if_open`), and match Sciget window title/icon. | Reuses 100% of `gowin`'s existing OpenGL presenter, cursor warp, and clipboard code immediately. | Still a second OS process owning the Glass window; macOS `Accessory` windows can have subtle Cmd+Tab / Mission Control / menu-bar focus differences that must be tested on hardware. |

> [!TIP]
> **Recommendation:** Target **Option 5A (Rune-rendered Glass surface)** as the primary architecture for "all nicely integrated" UX (especially since it also lets JupyterLab and Linux Desktop live side-by-side in the same app with zero AppKit cross-process friction), while keeping **Option 5B** as the fast fallback if shared-memory frame latency or cursor/input parity proves too high during M0.

---

## 3. Cargo Workspace & Crate Layout (`scigetorg/sciget-app-v2`)

Unidirectional dependency graph (`app -> adapters -> {core, ndappx}`):

```text
sciget-app-v2/
├── Cargo.toml                  # Workspace, Rust 2024, BSD-3-Clause
├── rust-toolchain.toml         # Pinned rustc matching Rune (1.99.1)
├── rune.toml / .rune-pin.json  # Pinned anomalyco/rune dev commit
├── third_party/ndappx/
│   └── headless.openapi.json   # Vendored from pinned crumblecracker commit
├── crates/
│   ├── core/       # sciget-core: zero I/O, zero Rune. Domain types, pure session
│   │               # reducer `step(&mut Session, Event) -> Vec<Effect>`, catalog
│   │               # validator, settings model, typed Docker/Podman argv builders.
│   ├── ndappx/     # sciget-ndappx: NeurodeskAppX v1 protocol — child supervisor,
│   │               # readiness parser, bearer-auth loopback HTTP client, idempotency
│   │               # ledger, 500 ms poller, shutdown ladder (+ Glass stream client if 5A).
│   ├── adapters/   # sciget-adapters: Backend trait + BuiltinVm, Docker, Podman,
│   │               # Remote; catalog & release-history fetch + atomic cache; prefs
│   │               # & Electron settings import; PostHog telemetry; file logging.
│   ├── webview/    # sciget-webview: cross-platform in-app Jupyter window wrapper
│   │               # (macOS/Win/X11: El::native_view + wry; Linux Wayland: same-app-id
│   │               # GTK/WebKitGTK window; navigation guard, downloads, partitions).
│   ├── app/        # sciget-app-v2: Rune binary — AppState, SciGet palette theme,
│   │               # Catalog/Session/Jupyter/Desktop views, scenes, menus, tray, updater.
│   └── testkit/    # sciget-testkit (dev-only): fake-ndappx (binary + in-process),
│                   # fake docker/podman shim, recorded fixtures, ScriptedBackend.
└── xtask/          # fetch-ndappx (checksummed), custom macOS inside-out signing &
                    # notarization, NSIS/RPM packaging, snapshot bless, coverage ledgers.
```

- **Concurrency:** Worker threads (`rune::task::spawn` / `serve` + `AppHandle::update`) + blocking `ureq` (proxies/redirects/cookies disabled) — no Tokio runtime needed.
- **Secrets:** Both `ndappx` bearer token and Jupyter token live in redacted secret types (never logged, serialized to prefs, or sent to telemetry).
- **Container invariants preserved:** Typed `std::process::Command` arrays (no shell scripts, no recursive `chmod 777`, no global process kill); preserves `127.0.0.1:<port>:8888`, `neurodeskapp-<uid>`, MATLAB-preserving single-user MAC `88:75:56:ef:3e:d6` / Podman IP `10.88.0.10` and shared-host per-user MAC, `neurodesk-home` volume, `~/neurodesktop-storage`, Linux `/proc/mounts` NFS check (5 s timeout), and container ownership labels.

---

## 4. Packaging, Signing & Updates

| Platform | Distribution | VM support | Signing & Packaging Notes |
| --- | --- | --- | --- |
| **macOS ARM64** | Signed, notarized `.dmg` & `.zip` | Built-in VM (macOS 15+, Hypervisor.framework) + Docker/Podman/Remote | Stage via `rune bundle`, place `NeurodeskAppX` in `Contents/Helpers/`, run **custom inside-out `codesign`** (helper signed with `com.apple.security.hypervisor`; outer `.app` signed *without* `--deep` and *without* hypervisor entitlement), then notarize & staple. |
| **macOS Intel (x64)** | Signed, notarized `.dmg` & `.zip` (or dropped — confirm below) | Docker, Podman, Remote only | No `NeurodeskAppX` binary bundled. |
| **Windows x64** | Signed per-user **NSIS** installer + portable ZIP | Built-in VM (WHP) + Docker/Podman/Remote | Stage `win-dir` via `rune bundle`, package with custom NSIS script, Authenticode-sign Rune + `NeurodeskAppX.exe` + installer. |
| **Linux x64** | `.deb`, `.rpm`, AppImage | Built-in VM (KVM + VirGL) + Docker/Podman/Remote | Stage `linux-dir`, install `NeurodeskAppX` under `libexec`, build `.deb`/AppImage via `rune bundle` and `.rpm` via `cargo-generate-rpm`/`nfpm`, include reviewed Ubuntu 23.10+ Docker AppArmor profile. |
| **Linux ARM64** | `.deb`, `.rpm` | Built-in VM (KVM, software) + Docker/Podman/Remote | Same packaging pipeline without VirGL requirement. |

- **Updates:** `rune-update` over GitHub Releases with Ed25519-signed manifests, updating Rune + `NeurodeskAppX` atomically as one release (applied only after active sessions stop cleanly). System `.deb`/`.rpm` updates stay with the OS package manager.

---

## 5. Testing Strategy

Three machine-checked ledgers on every PR:
1. **State ledger:** Every `Session` and `Overlay` variant has a registered `--scene` (light & dark).
2. **Control ledger:** Every keyed interactive control in `--tree` is exercised by a test/script.
3. **Transition ledger:** Every accepted `(Session, Event)` pair in `sciget-core::step` has a reducer test.

Tiers **T0–T4** run on every PR with no display, no network, and no VM (`cargo test --workspace` + `cargo xtask snapshots --check` on Linux CPU painter with embedded fonts + `rune::Runtime` + `rune-a11y` audit + `fake-ndappx` OpenAPI 3.1 validation). **T5** runs nightly and pre-release against real `NeurodeskAppX --headless` (KVM/Hypervisor), real Docker, and an in-app webview smoke test (JupyterLab load, PDF render, terminal WebSocket, navigation guard, clean close).

---

## 6. Phased Roadmap

- **M0 — Repo & Spikes (Prove all platform risks first):**
  1. Create `scigetorg/sciget-app-v2`, scaffold with `rune new`, pin Rune `dev` rev, set up 3-OS CI.
  2. **Spike 1 (In-app Jupyter WebView):** Verify `El::native_view` + `wry` (`WKWebView` on macOS, `WebView2` on Windows, `WebKitGTK` on Linux X11 + same-`app_id` GTK window on Linux Wayland) loading a local JupyterLab server (notebooks, terminals, PDFs, navigation guard, clean teardown).
  3. **Spike 2 (Integrated Glass Desktop):** Verify Option 5A (shared-memory framebuffer + input stream in `neurodesk/crumblecracker` rendered in a Rune window) vs. Option 5B (Accessory-mode `gowin` + macOS/Linux `glass_focus`) and lock the integration protocol.
  4. **Spike 3 (macOS inside-out signing):** Prove signed, notarized `.app` + `Contents/Helpers/NeurodeskAppX` booting a real VM on Apple Silicon.
  5. **Catalog prep:** Add `ndappx` VM image/compatibility schema field in `scigetorg/apps-catalog`.
- **M1 — Built-in VM Vertical Slice:**
  - `sciget-core`, `sciget-ndappx`, `sciget-webview`, `sciget-testkit`, and minimal `sciget-app-v2`: launch Neurodesktop on Built-in VM, real pull progress, boot, integrated Glass desktop window, in-app JupyterLab window, Stop, quit cleanup, failure/retry, basic storage/resource settings, T0–T4 green.
- **M2 — Full Backend & Feature Parity:**
  - Docker & Podman adapters (all `sciget-app` launch/MAC/NFS invariants), Remote connect + in-app Jupyter window + recents, full remote catalog with cache/validation, search/favorites/version menu/custom tag, full Settings + opt-in Electron settings import, Diagnostics & Log drawers, Consent & PostHog telemetry, Windows parity, nightly T5.
- **M3 — Packaging, Signing, Updates & Polish:**
  - Signed/notarized installers for macOS/Windows/Linux (`.dmg`/`.zip`, NSIS, `.deb`/`.rpm`/AppImage), `rune-update` Ed25519 flow, tray/keep-running, notifications, custom titlebar, Ubuntu AppArmor profile, Homebrew cask & docs.
- **M4 — Side-by-Side Public Beta & Cutover:**
  - Public beta under `org.sciget.desktop` beside `sciget-app`; explicit cutover only after beta validation and your sign-off.
