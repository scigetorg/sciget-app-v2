use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use rune::{CloseResponse, Env, QuitResponse, Runtime, Tx};
use sciget_adapters::{BuiltinVmAdapter, BuiltinVmConfig};
use sciget_core::{
    AttemptId, BackendKind, BootPhase, CvmfsMode, DesktopSurfaceState, Event, GpuChoice,
    GpuOutcome, HomeMode, JupyterWindowState, Session, SessionStage, SettingsTab, StopReason,
    TelemetryConsent, ThemeMode,
};
use sciget_ndappx::{GlassInputEvent, TcpGlassClient};

use crate::glass_host::physical_key_to_evdev;
use crate::runner::{EffectRunner, EventSink};
use crate::state::{AppState, Overlay, SCENES, redact_secrets};
use crate::view::{glass_window_view, jupyter_window_view, view};
use crate::{on_close_request, on_quit_request, on_quit_request_with_reason};

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

enum SinkMsg {
    Event(Event, Option<String>),
    GlassStream(AttemptId, String, TcpGlassClient),
}

struct ChannelSink {
    tx: mpsc::Sender<SinkMsg>,
}

impl EventSink for ChannelSink {
    fn emit(&self, event: Event, log_line: Option<String>) {
        let _ = self.tx.send(SinkMsg::Event(event, log_line));
    }

    fn on_glass_stream_connected(
        &self,
        attempt: AttemptId,
        vm_id: String,
        client: TcpGlassClient,
    ) {
        let _ = self
            .tx
            .send(SinkMsg::GlassStream(attempt, vm_id, client));
    }
}

fn fake_ndappx_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let bin_name = if cfg!(target_os = "windows") {
            "fake-ndappx.exe"
        } else {
            "fake-ndappx"
        };
        if let Ok(exe) = std::env::current_exe()
            && let Some(deps_dir) = exe.parent()
            && let Some(profile_dir) = deps_dir.parent()
        {
            let candidate = profile_dir.join(bin_name);
            if candidate.is_file() {
                return candidate;
            }
        }
        let status = Command::new(env!("CARGO"))
            .args(["build", "-p", "sciget-testkit", "--bin", "fake-ndappx"])
            .status()
            .expect("invoke cargo build for fake-ndappx");
        assert!(status.success(), "building fake-ndappx failed");
        let exe = std::env::current_exe().expect("current_exe");
        exe.parent()
            .and_then(|d| d.parent())
            .expect("target profile dir")
            .join(bin_name)
    })
    .clone()
}

type EventRx = mpsc::Receiver<SinkMsg>;

fn setup_t4_state(scenario: &str) -> (AppState, Arc<EffectRunner>, EventRx, TempDirGuard) {
    let bin = fake_ndappx_binary();
    let cache_dir = std::env::temp_dir().join(format!(
        "sciget-app-v2-t4-{scenario}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&cache_dir).expect("create temp cache dir");

    let vm = Arc::new(BuiltinVmAdapter::new(BuiltinVmConfig {
        executable: Some(bin),
        cache_dir: Some(cache_dir.clone()),
        poll_interval: Duration::from_millis(5),
        ready_timeout: Duration::from_secs(10),
        pull_stall_limit: Duration::from_secs(3),
        child_env: vec![("FAKE_NDAPPX_SCENARIO".into(), scenario.into())],
    }));

    let (tx, rx) = mpsc::channel();
    let sink = Arc::new(ChannelSink { tx });
    let runner = Arc::new(EffectRunner::new(vm, sink));

    let mut state = AppState::default_for_scene();
    state.attach_runtime(Arc::clone(&runner), None);
    (state, runner, rx, TempDirGuard(cache_dir))
}

fn pump_until(
    state: &mut AppState,
    rx: &EventRx,
    timeout: Duration,
    mut pred: impl FnMut(&AppState, &[Event]) -> bool,
) -> Vec<Event> {
    let start = Instant::now();
    let mut seen = Vec::new();
    while !pred(state, &seen) {
        let remaining = timeout
            .checked_sub(start.elapsed())
            .expect("timed out waiting for T4 session condition");
        match rx
            .recv_timeout(remaining)
            .expect("timed out receiving Event from EffectRunner")
        {
            SinkMsg::Event(ev, log_line) => {
                if let Some(line) = log_line {
                    state.push_log(line);
                }
                seen.push(ev.clone());
                state.dispatch(ev);
            }
            SinkMsg::GlassStream(attempt, vm_id, client) => {
                let mut tx = Tx::default();
                state.attach_glass_stream(attempt, &vm_id, client, &mut tx);
                seen.push(Event::DesktopOpened { attempt });
            }
        }
    }
    seen
}

fn click_key(rt: &mut Runtime<AppState>, key: &str, t: f64) {
    let (x, y) = rt
        .find(key)
        .unwrap_or_else(|| panic!("expected control key '{key}' to be present"));
    rt.pointer_down(x, y);
    rt.pointer_up(x, y);
    rt.frame(t);
}

#[test]
fn state_ledger_every_scene_renders_in_light_and_dark() {
    for &(name, setup) in SCENES {
        for dark in [false, true] {
            let mut s = AppState::default_for_scene();
            setup(&mut s);
            let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(dark, 1.0));
            rt.frame(0.0);
            assert!(
                rt.find("top-bar").is_some()
                    || rt.find("glass-top-bar").is_some()
                    || rt.find("jupyter-top-bar").is_some(),
                "scene '{name}' (dark={dark}) did not render a top bar"
            );
        }
    }
}

#[test]
fn t2_catalog_launch_favorite_and_quit_guard() {
    let mut rt = Runtime::new(
        AppState::default_for_scene(),
        view,
        (980.0, 680.0),
        Env::new(true, 1.0),
    );
    rt.frame(0.0);

    click_key(&mut rt, "fav-neuroimaging", 0.1);
    assert!(rt.state.is_favorite("neuroimaging"));

    click_key(&mut rt, "launch-neuroimaging", 0.2);
    assert!(matches!(rt.state.session, Session::Preflight { .. }));
    assert!(rt.find("session-progress-card").is_some());

    // Without an installed tray icon (e.g. headless or GNOME without SNI), closing with an
    // active session MUST show ConfirmQuit rather than stranding the user with a hidden window.
    let mut close_resp = CloseResponse::Close;
    rt.update(|s: &mut AppState, tx: &mut Tx| close_resp = on_close_request(s, tx));
    rt.frame(0.25);
    assert_eq!(close_resp, CloseResponse::Defer);
    assert_eq!(rt.state.overlay, Overlay::ConfirmQuit);

    // When a system tray IS installed and keep_running_in_tray is enabled, closing hides to tray.
    rt.update(|s: &mut AppState, tx: &mut Tx| {
        s.overlay = Overlay::None;
        s.tray_host.mark_installed_for_test();
        close_resp = on_close_request(s, tx);
    });
    rt.frame(0.3);
    assert_eq!(close_resp, CloseResponse::Defer);
    assert_eq!(rt.state.overlay, Overlay::None);
    assert!(rt.state.tray_notified);

    // Explicit Quit (Cmd+Q / Quit menu) always guards an active session with ConfirmQuit.
    let mut quit_resp = QuitResponse::Quit;
    rt.update(|s: &mut AppState, tx: &mut Tx| quit_resp = on_quit_request(s, tx));
    assert_eq!(quit_resp, QuitResponse::Defer);
    assert_eq!(rt.state.overlay, Overlay::ConfirmQuit);

    // With keep_running_in_tray disabled, closing the window also guards with ConfirmQuit.
    rt.update(|s: &mut AppState, tx: &mut Tx| {
        s.overlay = Overlay::None;
        s.settings.keep_running_in_tray = false;
        close_resp = on_close_request(s, tx);
    });
    assert_eq!(close_resp, CloseResponse::Defer);
    assert_eq!(rt.state.overlay, Overlay::ConfirmQuit);
}

#[test]
fn t2_engine_picker_and_telemetry_consent_flows() {
    let mut rt = Runtime::new(
        AppState::default_for_scene(),
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    rt.frame(0.0);

    click_key(&mut rt, "btn-engine-picker", 0.1);
    assert_eq!(rt.state.overlay, Overlay::EnginePicker);

    click_key(&mut rt, "select-engine-Docker", 0.2);
    assert_eq!(rt.state.settings.default_backend, BackendKind::Docker);
    assert_eq!(rt.state.overlay, Overlay::None);

    rt.update(|s: &mut AppState, _| s.overlay = Overlay::Consent);
    rt.frame(0.3);
    click_key(&mut rt, "btn-consent-accept", 0.4);
    assert_eq!(rt.state.settings.telemetry_consent, TelemetryConsent::On);
    assert_eq!(rt.state.overlay, Overlay::None);
}

#[test]
fn t2_settings_interactive_controls_and_folder_picker() {
    let mut rt = Runtime::new(
        AppState::default_for_scene(),
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    rt.frame(0.0);

    click_key(&mut rt, "btn-open-settings", 0.1);
    assert_eq!(rt.state.overlay, Overlay::Settings(SettingsTab::General));

    // General: Theme Light / Dark / System + tray toggle + backend buttons.
    click_key(&mut rt, "btn-theme-dark", 0.2);
    assert_eq!(rt.state.settings.theme, ThemeMode::Dark);
    click_key(&mut rt, "btn-theme-light", 0.3);
    assert_eq!(rt.state.settings.theme, ThemeMode::Light);
    click_key(&mut rt, "btn-theme-system", 0.4);
    assert_eq!(rt.state.settings.theme, ThemeMode::System);

    let prev_tray = rt.state.settings.keep_running_in_tray;
    click_key(&mut rt, "btn-settings-toggle-tray", 0.5);
    assert_eq!(rt.state.settings.keep_running_in_tray, !prev_tray);

    click_key(&mut rt, "btn-settings-backend-Docker", 0.6);
    assert_eq!(rt.state.settings.default_backend, BackendKind::Docker);
    click_key(&mut rt, "btn-settings-backend-BuiltinVm", 0.7);
    assert_eq!(rt.state.settings.default_backend, BackendKind::BuiltinVm);

    // Resources: CPU, RAM, GPU Auto/On/Off.
    click_key(&mut rt, "settings-tab-Resources", 0.8);
    assert_eq!(rt.state.overlay, Overlay::Settings(SettingsTab::Resources));

    let base_cpus = rt.state.settings.resources.cpus;
    click_key(&mut rt, "btn-settings-cpu-inc", 0.9);
    assert_eq!(rt.state.settings.resources.cpus, base_cpus + 1);
    click_key(&mut rt, "btn-settings-cpu-dec", 1.0);
    assert_eq!(rt.state.settings.resources.cpus, base_cpus);

    let base_ram = rt.state.settings.resources.memory_mib;
    click_key(&mut rt, "btn-settings-ram-inc", 1.1);
    assert_eq!(rt.state.settings.resources.memory_mib, base_ram + 1024);
    click_key(&mut rt, "btn-settings-ram-dec", 1.2);
    assert_eq!(rt.state.settings.resources.memory_mib, base_ram);

    click_key(&mut rt, "btn-settings-gpu-on", 1.3);
    assert_eq!(rt.state.settings.resources.gpu, GpuChoice::On);
    click_key(&mut rt, "btn-settings-gpu-off", 1.4);
    assert_eq!(rt.state.settings.resources.gpu, GpuChoice::Off);
    click_key(&mut rt, "btn-settings-gpu-auto", 1.5);
    assert_eq!(rt.state.settings.resources.gpu, GpuChoice::Auto);

    // Storage: folder picker via Tx::open_folder, reset, home & CVMFS modes.
    click_key(&mut rt, "settings-tab-Storage", 1.6);
    click_key(&mut rt, "btn-settings-browse-storage", 1.7);
    rt.resolve_file_dialog(Some(PathBuf::from("/data/neurodesk-storage")))
        .expect("resolve pending folder dialog");
    rt.frame(1.8);
    assert_eq!(
        rt.state.settings.storage_directory,
        "/data/neurodesk-storage"
    );

    click_key(&mut rt, "btn-settings-reset-storage", 1.9);
    assert_eq!(
        rt.state.settings.storage_directory,
        "~/neurodesktop-storage"
    );

    click_key(&mut rt, "btn-settings-home-ephemeral", 2.0);
    assert_eq!(rt.state.settings.home_mode, HomeMode::Ephemeral);
    click_key(&mut rt, "btn-settings-home-persistent", 2.1);
    assert_eq!(rt.state.settings.home_mode, HomeMode::Persistent);

    click_key(&mut rt, "btn-settings-cvmfs-download", 2.2);
    assert_eq!(rt.state.settings.cvmfs_mode, CvmfsMode::Download);
    click_key(&mut rt, "btn-settings-cvmfs-stream", 2.3);
    assert_eq!(rt.state.settings.cvmfs_mode, CvmfsMode::Stream);
}

#[test]
fn t2_diagnostics_drawer_and_jupyter_window_strip_tokens() {
    let mut s = AppState::default_for_scene();
    SCENES
        .iter()
        .find(|&&(name, _)| name == "running-vm")
        .unwrap()
        .1(&mut s);

    let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(true, 1.0));
    rt.frame(0.0);

    click_key(&mut rt, "btn-toggle-diagnostics", 0.1);
    assert!(rt.state.diagnostics_open);
    assert!(rt.find("diagnostics-drawer").is_some());

    click_key(&mut rt, "btn-diagnostics-toggle-logs", 0.2);
    assert!(rt.state.diagnostics_show_logs);
    assert!(rt.find("diagnostics-log-tail").is_some());

    let report = rt.state.redacted_diagnostics_report();
    assert!(report.contains("http://127.0.0.1:18888/lab"));
    assert!(!report.contains("token="));
    assert!(!report.contains("?token"));

    click_key(&mut rt, "btn-diagnostics-copy-report", 0.3);
    assert!(rt.state.status_notice.is_some());

    click_key(&mut rt, "btn-diagnostics-close", 0.4);
    assert!(!rt.state.diagnostics_open);

    // Render the secondary in-app Jupyter window view and verify toolbar & token stripping.
    let jup_state = rt.state.clone();
    let mut jup_rt = Runtime::new(
        jup_state,
        jupyter_window_view,
        (1180.0, 800.0),
        Env::new(true, 1.0),
    );
    jup_rt.frame(0.0);
    assert!(jup_rt.find("jupyter-top-bar").is_some());
    assert!(jup_rt.find("jupyter-native-view").is_some());
    assert_eq!(
        jup_rt.state.sanitized_jupyter_url().as_deref(),
        Some("http://127.0.0.1:18888/lab")
    );

    click_key(&mut jup_rt, "btn-jupyter-reload", 0.1);
    click_key(&mut jup_rt, "btn-jupyter-copy-url", 0.2);
    assert!(jup_rt.state.status_notice.is_some());
    click_key(&mut jup_rt, "btn-jupyter-diagnostics", 0.3);
    assert!(jup_rt.state.diagnostics_open);
    click_key(&mut jup_rt, "btn-jupyter-stop", 0.4);
    assert_eq!(jup_rt.state.overlay, Overlay::ConfirmStop);
}

#[test]
fn t2_redacted_diagnostics_scrubs_tokens_from_logs_and_stderr() {
    let hex64 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let raw = format!(
        "GET http://127.0.0.1:18888/lab?token=mysecret&foo=1 Authorization: Bearer abcdef123 raw={hex64}"
    );
    let clean = redact_secrets(&raw);
    assert!(!clean.contains("mysecret"));
    assert!(!clean.contains("abcdef123"));
    assert!(!clean.contains(hex64));
    assert!(clean.contains("token=[REDACTED]"));
    assert!(clean.contains("Bearer [REDACTED]"));
    assert!(clean.contains("[REDACTED_HEX_TOKEN]"));
}

#[test]
fn t4_full_stack_ok_launch_desktop_jupyter_and_stop() {
    let (mut state, runner, rx, _guard) = setup_t4_state("ok");

    state.launch_entry("neuroimaging");
    assert!(matches!(state.session, Session::Preflight { .. }));

    let seen = pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Running { .. })
    });

    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::PreflightPassed { .. })),
        "expected PreflightPassed event"
    );
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::PullProgress { .. })),
        "expected PullProgress event"
    );
    assert!(
        seen.iter().any(|e| matches!(
            e,
            Event::BootPhaseChanged {
                phase: BootPhase::StartingJupyter,
                ..
            }
        )),
        "expected BootPhase::StartingJupyter event"
    );

    match &state.session {
        Session::Running { running, .. } => {
            assert_eq!(running.vm_or_container_id, "vm_1");
            assert_eq!(running.jupyter_window, JupyterWindowState::Open);
            assert_eq!(
                running.gpu,
                GpuOutcome::HardwareAccelerated { renderer: None }
            );
            let ep = running.jupyter.as_ref().expect("jupyter endpoint");
            assert!(ep.base_url.starts_with("http://127.0.0.1:"));
            assert!(ep.base_url.ends_with("/lab"));
            assert!(!ep.base_url.contains("token="));
            assert!(
                ep.auth_url.expose().contains("?token="),
                "auth_url must append separate OpenAPI token"
            );
        }
        other => panic!("expected Running session, got {other:?}"),
    }
    assert!(state.jupyter_host.is_open());

    // Open integrated desktop through EffectRunner -> fake-ndappx Option 5A glass/stream.
    state.dispatch(Event::OpenDesktopRequested);
    pump_until(&mut state, &rx, Duration::from_secs(5), |s, _| {
        matches!(
            s.session,
            Session::Running { ref running, .. } if running.desktop == DesktopSurfaceState::Open
        )
    });
    for _ in 0..50 {
        if state.glass_host.frame_count() >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        state.glass_host.frame_count() >= 1,
        "expected live BGRA framebuffer from Option 5A glass stream"
    );
    assert_eq!(state.glass_host.surface_size(), (320, 200));

    // Stop cleanly -> closes Jupyter & Glass windows and reaps NeurodeskAppX child.
    state.dispatch(Event::StopRequested(StopReason::UserStop));
    assert!(!state.jupyter_host.is_open());
    assert!(!state.glass_host.is_connected());
    pump_until(&mut state, &rx, Duration::from_secs(5), |s, _| {
        matches!(s.session, Session::Idle)
    });
    assert!(!runner.has_active_supervisor());
}

#[test]
fn t2_glass_desktop_window_renders_live_pixels_and_forwards_input() {
    use sciget_testkit::{FakeNdappxServer, FakeScenario};

    let server = FakeNdappxServer::start(FakeScenario::Ok);
    let glass = TcpGlassClient::connect(&server.connection, "vm_1").unwrap();

    let mut state = AppState::default_for_scene();
    SCENES
        .iter()
        .find(|&&(n, _)| n == "running-vm")
        .unwrap()
        .1(&mut state);
    let mut tx = Tx::default();
    state
        .glass_host
        .open_with_stream("neurodesk", "vm_1", glass, None, &mut tx);

    for _ in 0..50 {
        if state.glass_host.frame_count() >= 1 && state.glass_host.guest_clipboard().is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(state.glass_host.surface_size(), (320, 200));
    assert_eq!(
        state.glass_host.guest_clipboard().as_deref(),
        Some("neurodesktop-ready")
    );

    let mut rt = Runtime::new(
        state,
        glass_window_view,
        (1000.0, 680.0),
        Env::new(true, 1.0),
    );
    rt.frame(0.0);
    assert!(rt.find("glass-top-bar").is_some());
    assert!(rt.find("glass-desktop-canvas").is_some());

    // Move and click inside the Glass canvas -> forwards mapped guest coordinates over TCP.
    let (cx, cy) = rt.find("glass-desktop-canvas").unwrap();
    rt.pointer_move(cx, cy);
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(0.1);

    // Send an explicit evdev key mapping sanity check.
    assert_eq!(physical_key_to_evdev(rune::PhysicalKeyCode::KeyA), Some(30));
    assert_eq!(
        physical_key_to_evdev(rune::PhysicalKeyCode::Enter),
        Some(28)
    );
    rt.state.glass_host.send_input(GlassInputEvent::Key {
        code: 30,
        down: true,
    });

    for _ in 0..50 {
        let inputs = server.recorded_glass_inputs();
        let has_ptr = inputs
            .iter()
            .any(|e| matches!(e, GlassInputEvent::Pointer { .. }));
        let has_key = inputs
            .iter()
            .any(|e| matches!(e, GlassInputEvent::Key { code: 30, down: true }));
        if has_ptr && has_key {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    let inputs = server.recorded_glass_inputs();
    assert!(
        inputs
            .iter()
            .any(|e| matches!(e, GlassInputEvent::Pointer { .. })),
        "expected pointer event forwarded from glass-desktop-canvas, got {inputs:?}"
    );
    assert!(
        inputs
            .iter()
            .any(|e| matches!(e, GlassInputEvent::Key { code: 30, down: true })),
        "expected key event forwarded to fake-ndappx glass stream"
    );

    rt.state.glass_host.close();
}

#[test]
fn t2_version_picker_legacy_import_and_telemetry_gating() {
    let mut rt = Runtime::new(
        AppState::default_for_scene(),
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    rt.update(|s: &mut AppState, _| {
        s.available_versions.insert(
            "neuroimaging".into(),
            vec!["2026-09-23".into(), "2026-07-11".into()],
        );
    });
    rt.frame(0.0);

    // Open VersionPicker on neuroimaging, select preset, then verify LaunchSpec uses it.
    click_key(&mut rt, "version-neuroimaging", 0.1);
    assert_eq!(
        rt.state.overlay,
        Overlay::VersionPicker("neuroimaging".into())
    );
    click_key(&mut rt, "version-preset-1", 0.2);
    assert_eq!(rt.state.overlay, Overlay::None);
    assert_eq!(
        rt.state
            .selected_versions
            .get("neuroimaging")
            .map(String::as_str),
        Some("2026-07-11")
    );

    // Reject an invalid custom tag and accept a valid custom tag.
    click_key(&mut rt, "version-neuroimaging", 0.3);
    rt.update(|s: &mut AppState, _| {
        s.custom_version_edit = rune::TextEdit::new("bad tag with spaces");
    });
    rt.frame(0.35);
    click_key(&mut rt, "btn-version-apply", 0.4);
    assert!(rt.state.custom_version_error.is_some());

    rt.update(|s: &mut AppState, _| {
        s.custom_version_edit = rune::TextEdit::new("2026-05-01");
    });
    rt.frame(0.45);
    click_key(&mut rt, "btn-version-apply", 0.5);
    assert_eq!(rt.state.overlay, Overlay::None);
    assert_eq!(
        rt.state
            .selected_versions
            .get("neuroimaging")
            .map(String::as_str),
        Some("2026-05-01")
    );

    // Read-only legacy Electron settings import via folder picker.
    let legacy_dir = std::env::temp_dir().join(format!(
        "sciget-legacy-t2-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(
        legacy_dir.join("settings.json"),
        r#"{"theme":"dark","engineType":"docker","neurodesktopStorageDirectory":"/mnt/neuro"}"#,
    )
    .unwrap();
    std::fs::write(legacy_dir.join("favorites.json"), r#"["neuroimaging"]"#).unwrap();
    std::fs::write(
        legacy_dir.join("app-data.json"),
        r#"{"recentRemoteUrls":[{"url":"https://play.neurodesk.org/lab?token=SECRET"}]}"#,
    )
    .unwrap();

    rt.update(|s: &mut AppState, _| s.overlay = Overlay::Settings(SettingsTab::Advanced));
    rt.frame(0.6);
    click_key(&mut rt, "btn-settings-import-legacy", 0.7);
    rt.resolve_file_dialog(Some(legacy_dir.clone()))
        .expect("resolve legacy import folder dialog");
    rt.frame(0.8);
    assert_eq!(rt.state.settings.theme, ThemeMode::Dark);
    assert_eq!(rt.state.settings.default_backend, BackendKind::Docker);
    assert_eq!(rt.state.settings.storage_directory, "/mnt/neuro");
    assert_eq!(
        rt.state.settings.recent_remote_urls,
        vec!["https://play.neurodesk.org/lab"]
    );
    let _ = std::fs::remove_dir_all(&legacy_dir);

    // Telemetry stays completely silent unless explicitly opted in.
    rt.state.record_telemetry_event("session_started", "ready");
    assert!(rt.state.last_telemetry_event.is_none());
    rt.state.set_telemetry_consent(TelemetryConsent::On);
    rt.state.record_telemetry_event("session_started", "ready");
    let ev = rt.state.last_telemetry_event.as_ref().expect("telemetry event");
    assert_eq!(ev.event, "session_started");
    assert_eq!(ev.properties.get("outcome").map(String::as_str), Some("ready"));
}

#[test]
fn t4_full_stack_gpu_fallback_maps_openapi_error() {
    let (mut state, runner, rx, _guard) = setup_t4_state("gpu_fallback");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Running { .. })
    });

    match &state.session {
        Session::Running { running, .. } => {
            assert_eq!(
                running.gpu,
                GpuOutcome::SoftwareFallback {
                    reason: "Host DRM render node unavailable".into()
                }
            );
        }
        other => panic!("expected Running with SoftwareFallback, got {other:?}"),
    }

    state.dispatch(Event::StopRequested(StopReason::UserStop));
    pump_until(&mut state, &rx, Duration::from_secs(5), |s, _| {
        matches!(s.session, Session::Idle)
    });
    assert!(!runner.has_active_supervisor());
}

#[test]
fn t4_full_stack_pull_failed() {
    let (mut state, runner, rx, _guard) = setup_t4_state("pull_failed");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Failed { .. })
    });

    match &state.session {
        Session::Failed { stage, error, .. } => {
            assert_eq!(*stage, SessionStage::Pulling);
            assert_eq!(error.code, "pull_failed");
        }
        other => panic!("expected Failed at Pulling, got {other:?}"),
    }
    assert!(!state.jupyter_host.is_open());
    runner.force_drop_supervisor();
}

#[test]
fn t4_full_stack_virtualization_denied() {
    let (mut state, runner, rx, _guard) = setup_t4_state("virtualization_denied");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Failed { .. })
    });

    match &state.session {
        Session::Failed { stage, error, .. } => {
            assert_eq!(*stage, SessionStage::Preflight);
            assert_eq!(error.code, "permission_denied");
        }
        other => panic!("expected Failed at Preflight, got {other:?}"),
    }
    runner.force_drop_supervisor();
}

#[test]
fn t4_full_stack_shutdown_504_once_retries_and_stops() {
    let (mut state, runner, rx, _guard) = setup_t4_state("shutdown_504_once");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Running { .. })
    });

    state.dispatch(Event::StopRequested(StopReason::UserStop));
    let seen = pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Idle)
    });

    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::ShutdownTimedOut { .. })),
        "expected HTTP 504 ShutdownTimedOut retry event before Stopped"
    );
    assert!(
        seen.iter().any(|e| matches!(e, Event::Stopped { .. })),
        "expected final Stopped event after 504 retry"
    );
    assert!(!runner.has_active_supervisor());
}

#[test]
fn t4_full_stack_cancel_during_pull_returns_idle_not_failed() {
    let (mut state, runner, rx, _guard) = setup_t4_state("slow_pull");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Pulling { .. })
    });

    state.dispatch(Event::CancelRequested);
    assert!(matches!(state.session, Session::Stopping { .. }));

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Idle)
    });
    assert!(!runner.has_active_supervisor());
}

#[test]
fn t4_full_stack_pull_may_take_hours() {
    let (mut state, _runner, rx, _guard) = setup_t4_state("two_hour_pull");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(20), |s, _| {
        assert!(
            !matches!(s.session, Session::Failed { .. }),
            "{:?}",
            s.session
        );
        matches!(s.session, Session::Running { .. })
    });
}

#[test]
fn t4_full_stack_pull_that_receives_nothing_fails() {
    let (mut state, runner, rx, _guard) = setup_t4_state("slow_pull");
    state.launch_entry("neuroimaging");

    pump_until(
        &mut state,
        &rx,
        Duration::from_secs(20),
        |s, _| matches!(&s.session, Session::Failed { error, .. } if error.code == "pull_stalled"),
    );
    assert!(!runner.has_active_supervisor());
}

#[test]
fn t4_full_stack_cancel_during_boot_returns_idle_not_failed() {
    let (mut state, runner, rx, _guard) = setup_t4_state("slow_boot");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Booting { .. })
    });

    state.dispatch(Event::CancelRequested);
    assert!(matches!(state.session, Session::Stopping { .. }));

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Idle)
    });
    assert!(!runner.has_active_supervisor());
}

#[test]
fn t4_full_stack_crash_while_running_is_detected_by_watcher() {
    let (mut state, runner, rx, _guard) = setup_t4_state("crash_while_running");
    state.launch_entry("neuroimaging");

    pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Running { .. })
    });

    let seen = pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Failed { .. })
    });
    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::BackendExitedUnexpectedly { .. })),
        "expected exit watcher to emit BackendExitedUnexpectedly while Running"
    );
    assert!(!state.jupyter_host.is_open());
    assert!(!runner.has_active_supervisor());
}

#[test]
fn t4_full_stack_exit_early_reports_backend_exited() {
    let (mut state, runner, rx, _guard) = setup_t4_state("exit_early");
    state.launch_entry("neuroimaging");

    let seen = pump_until(&mut state, &rx, Duration::from_secs(10), |s, _| {
        matches!(s.session, Session::Failed { .. })
    });

    assert!(
        seen.iter()
            .any(|e| matches!(e, Event::BackendExitedUnexpectedly { .. })),
        "expected BackendExitedUnexpectedly for exit_early"
    );
    match &state.session {
        Session::Failed { stage, error, .. } => {
            assert_eq!(*stage, SessionStage::Preflight);
            assert_eq!(error.code, "backend_exited");
        }
        other => panic!("expected Failed(backend_exited), got {other:?}"),
    }
    assert!(!runner.has_active_supervisor());
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button" | "textbox" | "text_input" | "switch" | "checkbox" | "radio" | "slider" | "tab"
    )
}

fn collect_keyed_interactive_controls(rt: &Runtime<AppState>, out: &mut BTreeSet<String>) {
    for el in rt.elements() {
        if let Some(key) = el.key
            && !el.disabled
            && !el.inert
            && is_interactive_role(el.role)
        {
            out.insert(key);
        }
    }
}

/// Control Coverage Ledger: discovers every enabled keyed interactive control rendered across
/// every scene (including every Settings tab, Diagnostics drawer, status notice, and the
/// secondary in-app Jupyter window) and verifies 100% of them are exercised in a live `Runtime`.
#[test]
fn control_coverage_ledger_every_keyed_interactive_control_is_exercised() {
    let mut discovered = BTreeSet::new();

    // 1. Discover controls across all registered main-window scenes.
    for &(_name, setup) in SCENES {
        let mut s = AppState::default_for_scene();
        setup(&mut s);
        let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
        rt.frame(0.0);
        collect_keyed_interactive_controls(&rt, &mut discovered);
    }

    // Also discover controls when Docker backend enables non-VM catalog cards,
    // when status notice is visible, when private disk logging is enabled,
    // and when the secondary Jupyter window is open.
    {
        let mut s = AppState::default_for_scene();
        s.settings.default_backend = BackendKind::Docker;
        s.status_notice = Some("Ready".into());
        let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
        rt.frame(0.0);
        collect_keyed_interactive_controls(&rt, &mut discovered);
    }
    let ledger_logs_tmp = std::env::temp_dir().join(format!(
        "sciget-ledger-logs-{}",
        uuid::Uuid::new_v4()
    ));
    let _ledger_logs_guard = TempDirGuard(ledger_logs_tmp.clone());
    let ledger_logging = sciget_adapters::init_app_logging_in(Some(ledger_logs_tmp.clone()));
    {
        let mut s = AppState::default_for_scene();
        s.attach_logging(ledger_logging.clone());
        s.overlay = Overlay::Settings(SettingsTab::Advanced);
        let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
        rt.frame(0.0);
        collect_keyed_interactive_controls(&rt, &mut discovered);
    }
    {
        let mut s = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(name, _)| name == "running-vm")
            .unwrap()
            .1(&mut s);
        s.attach_logging(ledger_logging.clone());
        s.diagnostics_open = true;
        let mut diag_rt = Runtime::new(s.clone(), view, (980.0, 680.0), Env::new(false, 1.0));
        diag_rt.frame(0.0);
        collect_keyed_interactive_controls(&diag_rt, &mut discovered);

        let mut rt = Runtime::new(s.clone(), jupyter_window_view, (1180.0, 800.0), Env::new(true, 1.0));
        rt.frame(0.0);
        collect_keyed_interactive_controls(&rt, &mut discovered);

        let mut glass_rt = Runtime::new(s, glass_window_view, (1180.0, 800.0), Env::new(true, 1.0));
        glass_rt.frame(0.0);
        collect_keyed_interactive_controls(&glass_rt, &mut discovered);
    }

    assert!(
        !discovered.is_empty(),
        "expected discovered interactive controls"
    );

    // 2. Exercise every discovered control via real Runtime pointer clicks / interactions.
    let mut exercised = BTreeSet::new();

    // Helper: clicks a key on `rt` and records it in `exercised`.
    let mut exercise_click = |rt: &mut Runtime<AppState>, key: &str, t: f64| {
        click_key(rt, key, t);
        exercised.insert(key.to_owned());
    };

    // Catalog + top-bar + notice controls (including Docker backend cards).
    {
        let mut s = AppState::default_for_scene();
        s.settings.default_backend = BackendKind::Docker;
        s.status_notice = Some("Notice".into());
        let catalog_ids: Vec<String> = s.catalog.entries.iter().map(|e| e.id.clone()).collect();
        let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
        rt.frame(0.0);

        exercise_click(&mut rt, "btn-dismiss-notice", 0.1);
        exercise_click(&mut rt, "catalog-search", 0.2);
        if rt.find("input").is_some() {
            exercise_click(&mut rt, "input", 0.25);
        }

        for (i, id) in catalog_ids.iter().enumerate() {
            let fav_key = format!("fav-{id}");
            if rt.find(&fav_key).is_some() {
                exercise_click(&mut rt, &fav_key, 0.3 + i as f64 * 0.05);
            }
        }
        // Launch & version-pick each catalog card from fresh Idle state so every launch-* and version-* control is exercised.
        for id in &catalog_ids {
            let mut ls = AppState::default_for_scene();
            ls.settings.default_backend = BackendKind::Docker;
            let mut lrt = Runtime::new(ls, view, (980.0, 680.0), Env::new(false, 1.0));
            lrt.frame(0.0);
            let ver_key = format!("version-{id}");
            if lrt.find(&ver_key).is_some() {
                exercise_click(&mut lrt, &ver_key, 0.05);
                lrt.update(|st: &mut AppState, _| st.overlay = Overlay::None);
                lrt.frame(0.08);
            }
            let launch_key = format!("launch-{id}");
            if lrt.find(&launch_key).is_some() {
                exercise_click(&mut lrt, &launch_key, 0.1);
            }
        }

        // Version picker overlay controls (presets + custom input + apply).
        {
            let mut vs = AppState::default_for_scene();
            SCENES
                .iter()
                .find(|&&(n, _)| n == "version-picker")
                .unwrap()
                .1(&mut vs);
            let mut vrt = Runtime::new(vs, view, (980.0, 680.0), Env::new(false, 1.0));
            vrt.frame(0.0);
            for idx in 0..4 {
                let pk = format!("version-preset-{idx}");
                if vrt.find(&pk).is_some() {
                    exercise_click(&mut vrt, &pk, 0.1 + idx as f64 * 0.1);
                    vrt.update(|st: &mut AppState, _| st.open_version_picker("neuroimaging"));
                    vrt.frame(0.15 + idx as f64 * 0.1);
                }
            }
            exercise_click(&mut vrt, "version-custom-input", 0.6);
            exercise_click(&mut vrt, "btn-version-apply", 0.7);
        }

        exercise_click(&mut rt, "btn-engine-picker", 1.0);
        for kind in [
            BackendKind::BuiltinVm,
            BackendKind::Docker,
            BackendKind::Podman,
        ] {
            rt.update(|st: &mut AppState, _| st.overlay = Overlay::EnginePicker);
            rt.frame(1.1);
            exercise_click(&mut rt, &format!("select-engine-{kind:?}"), 1.2);
        }

        rt.update(|st: &mut AppState, _| {
            st.settings.recent_remote_urls = vec!["https://play.neurodesk.org/".into()];
        });
        rt.frame(1.25);
        exercise_click(&mut rt, "btn-open-remote", 1.3);
        exercise_click(&mut rt, "remote-recent-0", 1.35);
        exercise_click(&mut rt, "remote-url-input", 1.4);
        exercise_click(&mut rt, "btn-connect-remote", 1.5);

        exercise_click(&mut rt, "btn-open-about", 1.6);
        exercise_click(&mut rt, "close", 1.7);
        assert_eq!(rt.state.overlay, Overlay::None);

        exercise_click(&mut rt, "btn-open-settings", 1.8);
    }

    // All Settings tabs and every control inside each tab.
    {
        let mut rt = Runtime::new(
            AppState::default_for_scene(),
            view,
            (980.0, 680.0),
            Env::new(false, 1.0),
        );
        rt.update(|st: &mut AppState, _| st.overlay = Overlay::Settings(SettingsTab::General));
        rt.frame(0.0);

        let tab_controls: &[(SettingsTab, &[&str])] = &[
            (
                SettingsTab::General,
                &[
                    "btn-theme-system",
                    "btn-theme-light",
                    "btn-theme-dark",
                    "btn-settings-backend-BuiltinVm",
                    "btn-settings-backend-Docker",
                    "btn-settings-backend-Podman",
                    "btn-settings-toggle-tray",
                ],
            ),
            (
                SettingsTab::Resources,
                &[
                    "btn-settings-cpu-dec",
                    "btn-settings-cpu-inc",
                    "btn-settings-ram-dec",
                    "btn-settings-ram-inc",
                    "btn-settings-gpu-auto",
                    "btn-settings-gpu-on",
                    "btn-settings-gpu-off",
                ],
            ),
            (
                SettingsTab::Storage,
                &[
                    "btn-settings-browse-storage",
                    "btn-settings-reset-storage",
                    "btn-settings-home-persistent",
                    "btn-settings-home-ephemeral",
                    "btn-settings-cvmfs-stream",
                    "btn-settings-cvmfs-download",
                ],
            ),
            (
                SettingsTab::Privacy,
                &["btn-settings-telemetry-off", "btn-settings-telemetry-on"],
            ),
            (
                SettingsTab::Updates,
                &[
                    "btn-settings-toggle-updates",
                    "btn-settings-channel-stable",
                    "btn-settings-channel-beta",
                    "btn-settings-check-updates",
                ],
            ),
            (
                SettingsTab::Advanced,
                &[
                    "btn-settings-refresh-catalog",
                    "btn-settings-import-legacy",
                    "btn-settings-reset-all",
                ],
            ),
        ];

        let mut t = 0.1;
        for &(tab, keys) in tab_controls {
            let tab_key = format!("settings-tab-{tab:?}");
            exercise_click(&mut rt, &tab_key, t);
            t += 0.1;
            for &key in keys {
                exercise_click(&mut rt, key, t);
                if key == "btn-settings-browse-storage" || key == "btn-settings-import-legacy" {
                    let _ = rt.resolve_file_dialog(None);
                    rt.frame(t + 0.05);
                }
                t += 0.1;
            }
        }

        // Also exercise enabled disk-logging controls in Settings -> Advanced.
        {
            let mut ls = AppState::default_for_scene();
            ls.attach_logging(ledger_logging.clone());
            ls.overlay = Overlay::Settings(SettingsTab::Advanced);
            let mut lrt = Runtime::new(ls, view, (980.0, 680.0), Env::new(false, 1.0));
            lrt.frame(0.0);
            exercise_click(&mut lrt, "btn-settings-open-logs-folder", 0.1);
            exercise_click(&mut lrt, "btn-settings-copy-log-path", 0.2);
        }

        // Also exercise the update download/open/copy buttons rendered in `settings-updates-available`
        // and `settings-updates-downloaded`.
        let mut us = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(n, _)| n == "settings-updates-available")
            .unwrap()
            .1(&mut us);
        let mut urt = Runtime::new(us, view, (980.0, 680.0), Env::new(false, 1.0));
        urt.frame(0.0);
        if urt.find("btn-settings-open-update-url").is_some() {
            exercise_click(&mut urt, "btn-settings-open-update-url", 0.1);
        }
        if urt.find("btn-settings-download-update").is_some() {
            exercise_click(&mut urt, "btn-settings-download-update", 0.2);
        }

        let mut ds = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(n, _)| n == "settings-updates-downloaded")
            .unwrap()
            .1(&mut ds);
        let mut drt = Runtime::new(ds, view, (980.0, 680.0), Env::new(false, 1.0));
        drt.frame(0.0);
        if drt.find("btn-settings-copy-update-path").is_some() {
            exercise_click(&mut drt, "btn-settings-copy-update-path", 0.1);
        }
        if drt.find("btn-settings-open-update-url").is_some() {
            exercise_click(&mut drt, "btn-settings-open-update-url", 0.2);
        }

        let mut rs = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(n, _)| n == "settings-updates-ready")
            .unwrap()
            .1(&mut rs);
        let mut rrt = Runtime::new(rs, view, (980.0, 680.0), Env::new(false, 1.0));
        rrt.frame(0.0);
        if rrt.find("btn-settings-apply-update").is_some() {
            exercise_click(&mut rrt, "btn-settings-apply-update", 0.1);
        }

        // Top-bar update pill opens Settings -> Updates directly.
        let mut ps = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(n, _)| n == "catalog-update-available")
            .unwrap()
            .1(&mut ps);
        let mut prt = Runtime::new(ps, view, (980.0, 680.0), Env::new(false, 1.0));
        prt.frame(0.0);
        if prt.find("btn-topbar-update-pill").is_some() {
            exercise_click(&mut prt, "btn-topbar-update-pill", 0.1);
            assert_eq!(prt.state.overlay, Overlay::Settings(SettingsTab::Updates));
        }
    }

    // Progress (Cancel + Logs), Running (Desktop + Jupyter + Diagnostics + Stop),
    // Failed (Retry + Software Retry + Dismiss), Consent, ConfirmStop, ConfirmQuit.
    {
        let mut s = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(n, _)| n == "pulling")
            .unwrap()
            .1(&mut s);
        let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
        rt.frame(0.0);
        exercise_click(&mut rt, "btn-toggle-logs", 0.1);
        exercise_click(&mut rt, "btn-cancel-session", 0.2);
    }
    {
        let mut s = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(n, _)| n == "running-vm")
            .unwrap()
            .1(&mut s);
        s.attach_logging(ledger_logging.clone());
        let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
        rt.frame(0.0);
        exercise_click(&mut rt, "btn-open-desktop", 0.1);
        exercise_click(&mut rt, "btn-open-jupyter", 0.2);
        exercise_click(&mut rt, "btn-toggle-diagnostics", 0.3);
        exercise_click(&mut rt, "btn-diagnostics-open-logs-folder", 0.32);
        exercise_click(&mut rt, "btn-diagnostics-copy-logs-path", 0.35);
        exercise_click(&mut rt, "btn-diagnostics-copy-report", 0.4);
        exercise_click(&mut rt, "btn-diagnostics-toggle-logs", 0.5);
        exercise_click(&mut rt, "btn-diagnostics-close", 0.6);
        exercise_click(&mut rt, "btn-stop-session", 0.7);
        exercise_click(&mut rt, "btn-confirm-stop-cancel", 0.8);
        exercise_click(&mut rt, "btn-stop-session", 0.9);
        exercise_click(&mut rt, "btn-confirm-stop-ok", 1.0);
    }
    {
        for key in ["btn-retry-session", "btn-retry-software", "btn-dismiss-failure"] {
            let mut s = AppState::default_for_scene();
            SCENES
                .iter()
                .find(|&&(n, _)| n == "failed")
                .unwrap()
                .1(&mut s);
            let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
            rt.frame(0.0);
            exercise_click(&mut rt, key, 0.1);
        }
    }
    {
        for key in ["btn-consent-decline", "btn-consent-accept"] {
            let mut s = AppState::default_for_scene();
            s.overlay = Overlay::Consent;
            let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
            rt.frame(0.0);
            exercise_click(&mut rt, key, 0.1);
        }
    }
    {
        for key in ["btn-confirm-quit-cancel", "btn-confirm-quit-ok"] {
            let mut s = AppState::default_for_scene();
            SCENES
                .iter()
                .find(|&&(n, _)| n == "confirm-quit")
                .unwrap()
                .1(&mut s);
            let mut rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
            rt.frame(0.0);
            exercise_click(&mut rt, key, 0.1);
        }
    }
    {
        let mut s = AppState::default_for_scene();
        SCENES
            .iter()
            .find(|&&(n, _)| n == "running-vm")
            .unwrap()
            .1(&mut s);
        let mut rt = Runtime::new(
            s.clone(),
            jupyter_window_view,
            (1180.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        for (i, key) in [
            "btn-jupyter-open-desktop",
            "btn-jupyter-reload",
            "btn-jupyter-copy-url",
            "btn-jupyter-diagnostics",
            "btn-jupyter-stop",
        ]
        .iter()
        .enumerate()
        {
            exercise_click(&mut rt, key, 0.1 + i as f64 * 0.1);
        }

        let mut glass_rt = Runtime::new(
            s,
            glass_window_view,
            (1180.0, 800.0),
            Env::new(true, 1.0),
        );
        glass_rt.frame(0.0);
        for (i, key) in [
            "btn-glass-open-jupyter",
            "btn-glass-sync-clipboard",
            "btn-glass-diagnostics",
            "btn-glass-stop",
        ]
        .iter()
        .enumerate()
        {
            exercise_click(&mut glass_rt, key, 0.1 + i as f64 * 0.1);
        }
    }

    if let Some(writer) = ledger_logging.writer {
        writer.shutdown();
    }

    // 3. Machine-checked ledger assertion: every discovered keyed control must be exercised!
    let uncovered: Vec<&String> = discovered
        .iter()
        .filter(|k| !exercised.contains(*k))
        .collect();
    assert!(
        uncovered.is_empty(),
        "Control Coverage Ledger FAILED — unexercised keyed interactive controls: {uncovered:?}\nDiscovered: {discovered:?}"
    );
}

#[test]
fn t2_tray_menu_and_keep_running_close_behavior() {
    use rune::tray::TrayItem;

    use crate::shell::{build_tray_menu, sciget_tray_icon, tray_tooltip};

    // Tray icon generates cleanly and menu adapts to Idle vs Running sessions.
    let _icon = sciget_tray_icon();
    let idle_menu = build_tray_menu(&Session::Idle);
    assert!(idle_menu.iter().any(|i| matches!(i, TrayItem::Action { id, .. } if id == "show")));
    assert!(idle_menu.iter().any(|i| matches!(i, TrayItem::Action { id, .. } if id == "quit")));
    assert!(!idle_menu.iter().any(|i| matches!(i, TrayItem::Action { id, .. } if id == "open-desktop")));

    let mut running_state = AppState::default_for_scene();
    SCENES
        .iter()
        .find(|&&(n, _)| n == "running-vm")
        .unwrap()
        .1(&mut running_state);
    let running_menu = build_tray_menu(&running_state.session);
    assert!(
        running_menu
            .iter()
            .any(|i| matches!(i, TrayItem::Action { id, .. } if id == "open-desktop"))
    );
    assert!(
        running_menu
            .iter()
            .any(|i| matches!(i, TrayItem::Action { id, .. } if id == "open-jupyter"))
    );
    assert!(tray_tooltip(&running_state.session).contains("running"));

    // Stopping state must NOT offer a redundant "Cancel / Stop Session" menu item.
    let mut stopping_state = AppState::default_for_scene();
    SCENES
        .iter()
        .find(|&&(n, _)| n == "stopping")
        .unwrap()
        .1(&mut stopping_state);
    let stopping_menu = build_tray_menu(&stopping_state.session);
    assert!(
        !stopping_menu
            .iter()
            .any(|i| matches!(i, TrayItem::Action { id, .. } if id == "stop-session")),
        "tray menu must not offer stop-session while already Stopping"
    );

    // Keep-running-in-tray defers window close only when a system tray is actually installed.
    running_state.settings.keep_running_in_tray = true;
    running_state.tray_host.mark_installed_for_test();
    let mut tx = Tx::default();
    let resp = on_close_request(&mut running_state, &mut tx);
    assert_eq!(resp, CloseResponse::Defer);
    assert_eq!(running_state.overlay, Overlay::None);
    assert!(running_state.status_notice.is_some());
    assert!(running_state.tray_notified);

    // Idle close without an installed tray closes cleanly (headless runs never hang).
    let mut idle_state = AppState::default_for_scene();
    let resp = on_close_request(&mut idle_state, &mut tx);
    assert_eq!(resp, CloseResponse::Close);
}

#[test]
fn t2_update_sequence_persists_non_regressing_and_separates_download_from_install() {
    use sciget_adapters::{
        PersistedUpdateSequence, UPDATE_CHANNEL, UPDATE_CHANNEL_BETA, UpdateChannel,
    };

    use crate::state::{UpdateCheckPhase, UpdateDownloadPhase, VerifiedUpdateOffer};

    let mut s = AppState::default_for_scene();
    let seq = PersistedUpdateSequence {
        channel: UPDATE_CHANNEL.into(),
        last_sequence: 7,
        last_digest: "sha256:deadbeef".into(),
    };
    // Memory-only Prefs must fail closed (Err) while still advancing the in-memory watermark.
    let mem_err = s
        .save_update_sequence(UpdateChannel::Stable, seq.clone())
        .expect_err("memory-only prefs must fail closed");
    assert!(mem_err.contains("memory-only"), "got: {mem_err}");
    assert_eq!(
        s.update_sequence_for(UpdateChannel::Stable),
        Some(&seq),
        "in-memory watermark must still advance when durable persistence fails"
    );

    // Durable Prefs succeeds and enforces independent per-channel monotonic non-regression.
    let durable_app_id = format!("org.sciget.desktop.test.{}", uuid::Uuid::new_v4().simple());
    let durable_prefs = rune::prefs::Prefs::open(&durable_app_id);
    if durable_prefs.is_persistent() {
        *s.prefs.borrow_mut() = durable_prefs;
        let seq_next = PersistedUpdateSequence {
            channel: UPDATE_CHANNEL.into(),
            last_sequence: 8,
            last_digest: "sha256:cafebabe".into(),
        };
        assert!(
            s.save_update_sequence(UpdateChannel::Stable, seq_next.clone())
                .is_ok()
        );
        assert_eq!(
            s.update_sequence_for(UpdateChannel::Stable),
            Some(&seq_next)
        );

        // Beta maintains its own independent watermark under `update_sequence_beta_v1`, so a
        // high Beta sequence never pollutes Stable (and vice versa).
        let beta_seq = PersistedUpdateSequence {
            channel: UPDATE_CHANNEL_BETA.into(),
            last_sequence: 99,
            last_digest: "sha256:beta99".into(),
        };
        assert!(
            s.save_update_sequence(UpdateChannel::Beta, beta_seq.clone())
                .is_ok()
        );
        assert_eq!(s.update_sequence_for(UpdateChannel::Beta), Some(&beta_seq));
        assert_eq!(
            s.update_sequence_for(UpdateChannel::Stable),
            Some(&seq_next)
        );

        // Re-opening durable Prefs confirms Stable uses `update_sequence_v1` and Beta uses `update_sequence_beta_v1`.
        let reopened = rune::prefs::Prefs::open(&durable_app_id);
        assert!(reopened.get::<String>("update_sequence_v1").is_some());
        assert!(reopened.get::<String>("update_sequence_beta_v1").is_some());

        // Stable can still advance to 9 (< beta's 99), while Beta rejects rollback below 99.
        let stable_9 = PersistedUpdateSequence {
            channel: UPDATE_CHANNEL.into(),
            last_sequence: 9,
            last_digest: "sha256:stable9".into(),
        };
        assert!(
            s.save_update_sequence(UpdateChannel::Stable, stable_9.clone())
                .is_ok()
        );
        assert!(
            s.save_update_sequence(
                UpdateChannel::Beta,
                PersistedUpdateSequence {
                    channel: UPDATE_CHANNEL_BETA.into(),
                    last_sequence: 98,
                    last_digest: "sha256:beta98".into(),
                },
            )
            .is_err()
        );
        // Same-sequence equivocation on Beta is rejected.
        assert!(
            s.save_update_sequence(
                UpdateChannel::Beta,
                PersistedUpdateSequence {
                    channel: UPDATE_CHANNEL_BETA.into(),
                    last_sequence: 99,
                    last_digest: "sha256:different".into(),
                },
            )
            .is_err()
        );
    }

    // Stale lower sequence or mismatched channel must never regress the stored sequence.
    let before = s.update_sequence_for(UpdateChannel::Stable).cloned();
    assert!(
        s.save_update_sequence(
            UpdateChannel::Stable,
            PersistedUpdateSequence {
                channel: UPDATE_CHANNEL.into(),
                last_sequence: 6,
                last_digest: "sha256:old".into(),
            },
        )
        .is_err()
    );
    assert_eq!(
        s.update_sequence_for(UpdateChannel::Stable).cloned(),
        before
    );
    assert!(
        s.save_update_sequence(
            UpdateChannel::Stable,
            PersistedUpdateSequence {
                channel: UPDATE_CHANNEL_BETA.into(),
                last_sequence: 199,
                last_digest: "sha256:beta".into(),
            },
        )
        .is_err()
    );
    assert_eq!(
        s.update_sequence_for(UpdateChannel::Stable).cloned(),
        before
    );

    // When an update is available and Idle, both verified download and release page buttons are enabled.
    let offer_v2 = VerifiedUpdateOffer {
        channel: s.settings.effective_update_channel(),
        version: "0.2.0".into(),
        release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0".into(),
        download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst".into(),
        sha256_hex: "0".repeat(64),
        size: 54_000_000,
    };
    s.overlay = Overlay::Settings(SettingsTab::Updates);
    s.update.apply_offer(offer_v2.clone());
    // A subsequent offline check failure must NOT clobber the already-verified offer!
    s.update.check = UpdateCheckPhase::Error("network unreachable".into());
    assert_eq!(
        s.update.top_bar_badge_label().as_deref(),
        Some("Update v0.2.0")
    );

    let mut idle_rt = Runtime::new(s.clone(), view, (980.0, 680.0), Env::new(false, 1.0));
    idle_rt.frame(0.0);
    for key in [
        "btn-settings-download-update",
        "btn-settings-open-update-url",
    ] {
        let idle_btn = idle_rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} present when Idle"));
        assert!(!idle_btn.disabled, "{key} must be enabled when Idle");
    }

    // When a session is active, downloading remains allowed (non-destructive background staging),
    // while opening the release page / installing stays disabled until the session stops.
    SCENES
        .iter()
        .find(|&&(n, _)| n == "running-vm")
        .unwrap()
        .1(&mut s);
    s.overlay = Overlay::Settings(SettingsTab::Updates);
    let mut active_rt = Runtime::new(s.clone(), view, (980.0, 680.0), Env::new(false, 1.0));
    active_rt.frame(0.0);
    let dl_btn = active_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("btn-settings-download-update"))
        .expect("download button present when Running");
    assert!(
        !dl_btn.disabled,
        "download should stay enabled during an active session"
    );
    let open_btn = active_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("btn-settings-open-update-url"))
        .expect("open release page button present when Running");
    assert!(
        open_btn.disabled,
        "open release page / install action must stay disabled while a session is active"
    );

    // Superseded download completion (v0.2.0 finishing after v0.3.0 was offered) must NOT become Ready.
    let offer_v3 = VerifiedUpdateOffer {
        channel: s.settings.effective_update_channel(),
        version: "0.3.0".into(),
        release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.3.0".into(),
        download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.3.0/Sciget-linux-x86_64.tar.zst".into(),
        sha256_hex: "1".repeat(64),
        size: 55_000_000,
    };
    s.update.apply_offer(offer_v3.clone());
    assert!(
        !s.update
            .apply_download_complete(&offer_v2, "/tmp/old-v2.tar.zst".into()),
        "superseded download completion must be ignored"
    );
    assert_eq!(s.update.download, UpdateDownloadPhase::Idle);
    assert_eq!(
        s.update.top_bar_badge_label().as_deref(),
        Some("Update v0.3.0")
    );

    // Matching download completion succeeds, and missing-file reconciliation triggers via ordinary Settings -> Updates tab click.
    assert!(
        s.update
            .apply_download_complete(&offer_v3, "/nonexistent/sciget/missing-update.tar.zst".into())
    );
    s.overlay = Overlay::Settings(SettingsTab::General);
    let mut tab_rt = Runtime::new(s.clone(), view, (980.0, 680.0), Env::new(false, 1.0));
    tab_rt.frame(0.0);
    click_key(&mut tab_rt, "settings-tab-Updates", 0.1);
    assert_eq!(tab_rt.state.update.download, UpdateDownloadPhase::Idle);
    assert!(tab_rt.state.update.offer.is_some());

    // A verified UpToDate outcome retires stale offers and downloads.
    tab_rt
        .state
        .update
        .apply_up_to_date("You are up to date (v0.3.0)".into());
    assert!(tab_rt.state.update.offer.is_none());
    assert_eq!(tab_rt.state.update.download, UpdateDownloadPhase::Idle);
    assert_eq!(tab_rt.state.update.top_bar_badge_label(), None);
}

#[test]
fn t2_diagnostics_and_settings_handle_enabled_and_disabled_disk_logging() {
    use rune::{PathAction, PathRequest};
    use sciget_adapters::init_app_logging_in;

    // 1. Disabled state (missing private app data dir): no bogus fallback path, actions omitted.
    let mut disabled_state = AppState::default_for_scene();
    disabled_state.attach_logging(init_app_logging_in(None));
    assert!(disabled_state.logs_dir().is_none());
    assert!(disabled_state.log_writer.is_none());
    let reason = disabled_state
        .log_disabled_reason
        .as_deref()
        .expect("disabled reason must be recorded");
    assert!(reason.contains("unavailable"), "unexpected reason: {reason}");

    let disabled_report = disabled_state.redacted_diagnostics_report();
    assert!(
        disabled_report.contains("App logs: Disabled"),
        "report should state disabled logging: {disabled_report}"
    );
    assert!(
        disabled_report.contains(reason),
        "report should include diagnostic reason: {disabled_report}"
    );
    assert!(
        !disabled_report.contains("sciget-app-v2-"),
        "report must never expose a random temp fallback path: {disabled_report}"
    );

    // Settings -> Advanced omits Open/Copy actions and displays wrapped disabled status inside dialog.
    disabled_state.overlay = Overlay::Settings(SettingsTab::Advanced);
    let mut settings_disabled_rt = Runtime::new(
        disabled_state.clone(),
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    settings_disabled_rt.frame(0.0);
    let status_el = settings_disabled_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("settings-logs-status"))
        .expect("settings-logs-status element present");
    let status_txt = status_el
        .text
        .as_deref()
        .expect("settings-logs-status renders text");
    assert!(
        status_txt.contains("Disabled") && status_txt.contains(reason),
        "settings-logs-status must show disabled status and reason, got: {status_txt}"
    );
    assert!(
        !status_txt.contains("sciget-app-v2-"),
        "settings-logs-status must never show a fallback temp path: {status_txt}"
    );
    let dialog_el = settings_disabled_rt
        .elements()
        .into_iter()
        .find(|e| e.role == "dialog")
        .expect("Settings dialog element");
    assert!(
        status_el.rect[0] >= dialog_el.rect[0] - 1.0
            && status_el.rect[0] + status_el.rect[2] <= dialog_el.rect[0] + dialog_el.rect[2] + 1.0,
        "settings-logs-status {:?} must stay within Settings dialog {:?}",
        status_el.rect,
        dialog_el.rect
    );
    assert!(
        settings_disabled_rt
            .find("btn-settings-open-logs-folder")
            .is_none(),
        "Open Logs Folder must be omitted when disk logging is disabled"
    );
    assert!(
        settings_disabled_rt
            .find("btn-settings-copy-log-path")
            .is_none(),
        "Copy Log Path must be omitted when disk logging is disabled"
    );

    // Session Diagnostics drawer also omits Open/Copy actions when disabled and wraps long reasons.
    let mut running_disabled = disabled_state.clone();
    running_disabled.overlay = Overlay::None;
    SCENES
        .iter()
        .find(|&&(n, _)| n == "running-vm")
        .unwrap()
        .1(&mut running_disabled);
    running_disabled.diagnostics_open = true;
    let mut diag_disabled_rt = Runtime::new(
        running_disabled,
        view,
        (980.0, 680.0),
        Env::new(true, 1.0),
    );
    diag_disabled_rt.frame(0.0);
    let diag_status_el = diag_disabled_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("diagnostics-logs-status"))
        .expect("diagnostics-logs-status element present");
    assert!(
        diag_status_el
            .text
            .as_deref()
            .is_some_and(|t| t.contains("Disabled") && t.contains(reason)),
        "diagnostics-logs-status text mismatch: {:?}",
        diag_status_el.text
    );
    assert!(
        diag_disabled_rt
            .find("btn-diagnostics-open-logs-folder")
            .is_none()
    );
    assert!(
        diag_disabled_rt
            .find("btn-diagnostics-copy-logs-path")
            .is_none()
    );
    assert!(
        diag_disabled_rt
            .find("btn-diagnostics-copy-report")
            .is_some()
    );

    // 2. Disabled state (long non-directory / symlink refusal): log_dir stays None, wraps inside dialog.
    let tmp = std::env::temp_dir().join(format!(
        "sciget-diag-logging-ui-test-{}",
        uuid::Uuid::new_v4()
    ));
    let _guard = TempDirGuard(tmp.clone());
    std::fs::create_dir_all(&tmp).unwrap();
    let bad_path = tmp.join("occupied-file-with-long-path-segment-for-wrapping-check");
    std::fs::write(&bad_path, b"not a directory").unwrap();

    let mut refused_state = AppState::default_for_scene();
    refused_state.attach_logging(init_app_logging_in(Some(bad_path)));
    assert!(refused_state.logs_dir().is_none());
    let refused_reason = refused_state.logs_disabled_reason().to_owned();
    assert!(refused_reason.contains("refusing to use non-directory or symlink"));
    let mut refused_settings = refused_state.clone();
    refused_settings.overlay = Overlay::Settings(SettingsTab::Advanced);
    let mut refused_rt = Runtime::new(
        refused_settings,
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    refused_rt.frame(0.0);
    let refused_status = refused_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("settings-logs-status"))
        .expect("settings-logs-status for refused path");
    let refused_dialog = refused_rt
        .elements()
        .into_iter()
        .find(|e| e.role == "dialog")
        .expect("Settings dialog for refused path");
    assert!(
        refused_status.rect[0] >= refused_dialog.rect[0] - 1.0
            && refused_status.rect[0] + refused_status.rect[2]
                <= refused_dialog.rect[0] + refused_dialog.rect[2] + 1.0
            && refused_status.rect[3] > 30.0,
        "long refused reason {:?} must wrap onto multiple lines inside Settings dialog {:?}",
        refused_status.rect,
        refused_dialog.rect
    );

    // Session Diagnostics drawer also wraps long refused reasons onto multiple lines.
    let mut refused_running = refused_state;
    refused_running.overlay = Overlay::None;
    SCENES
        .iter()
        .find(|&&(n, _)| n == "running-vm")
        .unwrap()
        .1(&mut refused_running);
    refused_running.diagnostics_open = true;
    let mut refused_diag_rt = Runtime::new(
        refused_running,
        view,
        (720.0, 520.0),
        Env::new(true, 1.0),
    );
    refused_diag_rt.frame(0.0);
    let refused_diag_status = refused_diag_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("diagnostics-logs-status"))
        .expect("diagnostics-logs-status for refused path");
    let refused_drawer = refused_diag_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("diagnostics-drawer"))
        .expect("diagnostics-drawer for refused path");
    assert!(
        refused_diag_status
            .text
            .as_deref()
            .is_some_and(|t| t.contains("Disabled") && t.contains(&refused_reason)),
        "diagnostics-logs-status text mismatch: {:?}",
        refused_diag_status.text
    );
    assert!(
        refused_diag_status.rect[0] >= refused_drawer.rect[0] - 1.0
            && refused_diag_status.rect[0] + refused_diag_status.rect[2]
                <= refused_drawer.rect[0] + refused_drawer.rect[2] + 1.0
            && refused_diag_status.rect[3] > 30.0,
        "long refused reason {:?} must wrap onto multiple lines inside diagnostics drawer {:?}",
        refused_diag_status.rect,
        refused_drawer.rect
    );

    // 3. Enabled state (real private directory): log_dir is Some, report shows dir, actions work.
    let active_logs_dir = tmp.join("private-logs");
    let mut enabled_state = AppState::default_for_scene();
    enabled_state.attach_logging(init_app_logging_in(Some(active_logs_dir.clone())));
    assert_eq!(enabled_state.logs_dir(), Some(active_logs_dir.as_path()));
    assert!(enabled_state.log_disabled_reason.is_none());

    let enabled_report = enabled_state.redacted_diagnostics_report();
    assert!(
        enabled_report.contains(&format!("App logs dir: {}", active_logs_dir.display())),
        "enabled report should show active logs dir: {enabled_report}"
    );

    // Settings -> Advanced renders and wires Open Logs Folder + Copy Log Path.
    enabled_state.overlay = Overlay::Settings(SettingsTab::Advanced);
    let mut settings_enabled_rt = Runtime::new(
        enabled_state.clone(),
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    settings_enabled_rt.frame(0.0);
    assert!(settings_enabled_rt.find("settings-logs-status").is_some());
    click_key(&mut settings_enabled_rt, "btn-settings-open-logs-folder", 0.1);
    assert_eq!(
        settings_enabled_rt.take_path_requests(),
        vec![PathRequest {
            path: active_logs_dir.clone(),
            action: PathAction::Open,
        }]
    );
    click_key(&mut settings_enabled_rt, "btn-settings-copy-log-path", 0.2);
    assert_eq!(
        settings_enabled_rt.state.status_notice.as_deref(),
        Some("Copied logs directory path")
    );

    // Session Diagnostics drawer renders at minimum window size (720x520) without clipping Close,
    // and wires Open Logs Folder + Copy Log Path.
    let mut running_enabled = enabled_state.clone();
    running_enabled.overlay = Overlay::None;
    SCENES
        .iter()
        .find(|&&(n, _)| n == "running-vm")
        .unwrap()
        .1(&mut running_enabled);
    running_enabled.diagnostics_open = true;
    let mut diag_enabled_rt = Runtime::new(
        running_enabled,
        view,
        (720.0, 520.0),
        Env::new(true, 1.0),
    );
    diag_enabled_rt.frame(0.0);
    let drawer_el = diag_enabled_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("diagnostics-drawer"))
        .expect("diagnostics-drawer at 720x520");
    let close_el = diag_enabled_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("btn-diagnostics-close"))
        .expect("btn-diagnostics-close at 720x520");
    assert!(
        close_el.rect[0] + close_el.rect[2] <= drawer_el.rect[0] + drawer_el.rect[2] + 1.0
            && close_el.rect[0] + close_el.rect[2] <= 720.0,
        "Close button {:?} must stay inside diagnostics-drawer {:?} at 720x520",
        close_el.rect,
        drawer_el.rect
    );
    click_key(&mut diag_enabled_rt, "btn-diagnostics-open-logs-folder", 0.1);
    assert_eq!(
        diag_enabled_rt.take_path_requests(),
        vec![PathRequest {
            path: active_logs_dir,
            action: PathAction::Open,
        }]
    );
    click_key(&mut diag_enabled_rt, "btn-diagnostics-copy-logs-path", 0.2);
    assert_eq!(
        diag_enabled_rt.state.status_notice.as_deref(),
        Some("Copied logs directory path")
    );

    if let Some(writer) = enabled_state.log_writer.take() {
        writer.shutdown();
    }
}

#[test]
fn t2_apply_gate_blocks_active_session_and_live_supervisor_while_allowing_background_staging() {
    use rune::QuitReason;
    use rune_update::machine::View as UpdaterView;
    use rune_update::platform::StageStep;
    use rune_update::service::{Progress as UpdaterProgress, Snapshot as UpdaterSnapshot};
    use sciget_adapters::InstallDeliveryMode;

    use crate::state::UpdateInPlacePhase;

    // 1. In-place Ready state enables Restart & Apply when Idle and no supervisor is running.
    let mut s = AppState::default_for_scene();
    s.overlay = Overlay::Settings(SettingsTab::Updates);
    s.update.delivery_mode = InstallDeliveryMode::InPlaceManaged;
    let ready_snap = UpdaterSnapshot {
        state: UpdaterView::Ready("0.2.0".into()),
        progress: None,
        staging: None,
        version: "0.1.0-alpha.5".into(),
        channel: "stable".into(),
    };
    assert!(s.update.sync_from_service(&ready_snap, None, None, None, None, false, false));
    assert_eq!(
        s.update.in_place,
        UpdateInPlacePhase::Ready {
            version: "0.2.0".into()
        }
    );
    assert_eq!(
        s.update.top_bar_badge_label().as_deref(),
        Some("Update v0.2.0 Ready")
    );
    assert!(!s.update_apply_blocked());

    let mut idle_rt = Runtime::new(s.clone(), view, (980.0, 680.0), Env::new(false, 1.0));
    idle_rt.frame(0.0);
    let apply_btn = idle_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("btn-settings-apply-update"))
        .expect("Restart & Apply button rendered when Ready");
    assert!(!apply_btn.disabled, "Restart & Apply must be enabled when Idle");

    let mut tx = Tx::default();
    assert_eq!(
        on_quit_request_with_reason(&mut s, QuitReason::Update, &mut tx),
        QuitResponse::Quit
    );

    // 2. Background staging progress renders cleanly even while a session is active.
    let mut staging_state = AppState::default_for_scene();
    SCENES
        .iter()
        .find(|&&(n, _)| n == "running-vm")
        .unwrap()
        .1(&mut staging_state);
    staging_state.overlay = Overlay::Settings(SettingsTab::Updates);
    staging_state.update.delivery_mode = InstallDeliveryMode::InPlaceManaged;
    let dl_snap = UpdaterSnapshot {
        state: UpdaterView::Downloading("0.2.0".into()),
        progress: Some(UpdaterProgress {
            step: StageStep::Downloading { delta: false },
            downloaded: 25_000_000,
            total: 50_000_000,
        }),
        staging: Some("0.2.0".into()),
        version: "0.1.0-alpha.5".into(),
        channel: "stable".into(),
    };
    assert!(staging_state.update.sync_from_service(&dl_snap, None, None, None, None, false, false));
    assert_eq!(
        staging_state.update.top_bar_badge_label().as_deref(),
        Some("Updating 50%")
    );

    // 3. Active session blocks Restart & Apply in UI, action handler, and QuitReason::Update hook.
    assert!(staging_state.update.sync_from_service(&ready_snap, None, None, None, None, false, false));
    assert!(staging_state.update_apply_blocked());
    let mut active_rt = Runtime::new(
        staging_state.clone(),
        view,
        (980.0, 680.0),
        Env::new(false, 1.0),
    );
    active_rt.frame(0.0);
    let disabled_btn = active_rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("btn-settings-apply-update"))
        .expect("Restart & Apply button present when Running");
    assert!(
        disabled_btn.disabled,
        "Restart & Apply must be disabled while a session is active"
    );
    staging_state.trigger_update_apply();
    assert_eq!(
        staging_state.update.in_place,
        UpdateInPlacePhase::Ready {
            version: "0.2.0".into()
        },
        "trigger_update_apply must refuse to enter Installing while session is active"
    );
    let mut tx_active = Tx::default();
    assert_eq!(
        on_quit_request_with_reason(&mut staging_state, QuitReason::Update, &mut tx_active),
        QuitResponse::Defer,
        "QuitReason::Update must defer/cancel while session is active"
    );

    // 4. Even when `session` is Idle, a live `NeurodeskAppX` supervisor (`has_active_supervisor`)
    // MUST still block Restart & Apply so Windows install dir locks cannot break swaps!
    let (mut sup_state, runner, rx, _guard) = setup_t4_state("ok");
    sup_state.launch_entry("neuroimaging");
    let _ = pump_until(&mut sup_state, &rx, Duration::from_secs(10), |st, _| {
        matches!(st.session, Session::Running { .. })
    });
    assert!(runner.has_active_supervisor());
    // Simulate a lingering supervisor even if session state returned to Idle.
    sup_state.session = Session::Idle;
    sup_state.overlay = Overlay::Settings(SettingsTab::Updates);
    sup_state.update.delivery_mode = InstallDeliveryMode::InPlaceManaged;
    sup_state.update.in_place = UpdateInPlacePhase::Ready {
        version: "0.2.0".into(),
    };
    assert!(
        sup_state.has_active_supervisor(),
        "live supervisor must be detected"
    );
    assert!(
        sup_state.update_apply_blocked(),
        "live supervisor alone must block Restart & Apply even when Session::Idle"
    );
    sup_state.trigger_update_apply();
    assert_eq!(
        sup_state.update.in_place,
        UpdateInPlacePhase::Ready {
            version: "0.2.0".into()
        },
        "trigger_update_apply must stay Ready while supervisor is alive"
    );
    let mut tx_sup = Tx::default();
    assert_eq!(
        on_quit_request_with_reason(&mut sup_state, QuitReason::Update, &mut tx_sup),
        QuitResponse::Defer,
        "QuitReason::Update must refuse while supervisor is alive"
    );

    // After tearing down the supervisor cleanly, apply is unblocked.
    runner.force_drop_supervisor();
    assert!(!sup_state.has_active_supervisor());
    assert!(!sup_state.update_apply_blocked());
    let mut tx_clean = Tx::default();
    assert_eq!(
        on_quit_request_with_reason(&mut sup_state, QuitReason::Update, &mut tx_clean),
        QuitResponse::Quit
    );

    // 5. A transient check error must NOT clobber an already-staged Ready bundle.
    let err_snap = UpdaterSnapshot {
        state: UpdaterView::Error("offline".into()),
        progress: None,
        staging: None,
        version: "0.1.0-alpha.5".into(),
        channel: "stable".into(),
    };
    sup_state.update.sync_from_service(
        &err_snap,
        Some("previous swap rolled back".into()),
        None,
        None,
        None,
        false,
        false,
    );
    assert_eq!(
        sup_state.update.in_place,
        UpdateInPlacePhase::Ready {
            version: "0.2.0".into()
        }
    );
    assert_eq!(
        sup_state.update.apply_error.as_deref(),
        Some("previous swap rolled back")
    );
}

#[test]
fn t2_failed_launch_retires_idle_supervisor_so_apply_is_not_blocked() {
    for mode in ["virtualization_denied", "pull_failed"] {
        let (mut state, runner, rx, _guard) = setup_t4_state(mode);
        state.launch_entry("neuroimaging");
        let _ = pump_until(&mut state, &rx, Duration::from_secs(10), |st, _| {
            matches!(st.session, Session::Failed { .. })
        });
        assert!(
            matches!(state.session, Session::Failed { .. }),
            "{mode}: session must enter Session::Failed"
        );
        assert!(
            !runner.has_active_supervisor(),
            "{mode}: failed launch must retire idle NeurodeskAppX supervisor"
        );
        assert!(
            !state.update_apply_blocked(),
            "{mode}: Restart & Apply must not remain blocked after launch failure"
        );
        state.dispatch(Event::DismissFailure);
        assert_eq!(state.session, Session::Idle);
        assert!(!runner.has_active_supervisor());
        assert!(!state.update_apply_blocked());
    }
}

#[test]
fn t2_dismiss_after_prior_failure_retry_and_shutdown_timeout_unblocks_apply() {
    let (mut state, runner, rx, _guard) = setup_t4_state("shutdown_504_always");

    // 1. Attempt 1 starts and fails (simulating an earlier failed launch setting `last_failed_attempt`).
    state.launch_entry("neuroimaging");
    let first_attempt = state.session.attempt().expect("attempt 1 started");
    state.dispatch(Event::Failed {
        attempt: first_attempt,
        error: sciget_core::SessionError {
            code: "pull_failed".into(),
            message: "transient network error".into(),
            phase: None,
            retryable: true,
            gpu_related: false,
        },
    });
    assert!(matches!(state.session, Session::Failed { .. }));

    // 2. User clicks Retry -> Attempt 2 boots to Running with a live NeurodeskAppX supervisor.
    let retry_attempt = state.next_attempt;
    state.next_attempt = retry_attempt.next();
    state.dispatch(Event::RetryRequested {
        attempt: retry_attempt,
        force_software_gpu: false,
    });
    let _ = pump_until(&mut state, &rx, Duration::from_secs(10), |st, _| {
        matches!(st.session, Session::Running { .. })
    });
    assert!(matches!(state.session, Session::Running { .. }));
    assert!(runner.has_active_supervisor());

    // 3. User stops the session; every `/v1/shutdown` returns HTTP 504 until `shutdown_timeout`.
    state.dispatch(Event::StopRequested(StopReason::UserStop));
    let _ = pump_until(&mut state, &rx, Duration::from_secs(10), |st, _| {
        matches!(st.session, Session::Failed { .. })
    });
    assert!(
        matches!(
            &state.session,
            Session::Failed { error, .. } if error.code == "shutdown_timeout"
        ),
        "expected Failed(shutdown_timeout), got: {:?}",
        state.session
    );

    // 4. User clicks Dismiss -> session returns to Idle, idle supervisor is cleanly retired,
    // and Restart & Apply is NOT left stuck blocked.
    state.dispatch(Event::DismissFailure);
    assert_eq!(state.session, Session::Idle);
    assert!(
        !runner.has_active_supervisor(),
        "dismissing shutdown_timeout after an earlier failure + retry must retire the idle supervisor"
    );
    assert!(
        !state.update_apply_blocked(),
        "Restart & Apply must be unblocked once shutdown_timeout is dismissed"
    );
}

#[test]
fn t2_installing_update_blocks_session_launch_and_retry() {
    use sciget_core::LaunchSpec;

    use crate::state::UpdateInPlacePhase;

    let mut s = AppState::default_for_scene();
    s.settings.default_backend = BackendKind::Docker;
    s.update.in_place = UpdateInPlacePhase::Installing {
        version: "0.2.0".into(),
    };
    assert!(s.is_update_installing());

    // State-layer refusal for catalog launch.
    s.launch_entry("neuroimaging");
    assert_eq!(
        s.session,
        Session::Idle,
        "launch_entry must refuse starting a session while update is Installing"
    );

    // UI Launch button must also be disabled while Installing.
    let mut rt = Runtime::new(s.clone(), view, (980.0, 680.0), Env::new(false, 1.0));
    rt.frame(0.0);
    let launch_btn = rt
        .elements()
        .into_iter()
        .find(|e| e.key.as_deref() == Some("launch-neuroimaging"))
        .expect("launch-neuroimaging button exists");
    assert!(
        launch_btn.disabled,
        "Launch button must be disabled while update is Installing"
    );

    // State-layer and UI refusal for RetryRequested from Session::Failed.
    let mut failed_s = AppState::default_for_scene();
    failed_s.session = Session::Failed {
        spec: LaunchSpec {
            app_id: "neuroimaging".into(),
            app_title: "Neuroimaging".into(),
            image: "vnmd/neurodesktop:latest".into(),
            version: "latest".into(),
            backend: BackendKind::BuiltinVm,
            resources: sciget_core::Resources::default(),
            storage_dir: String::new(),
            shares: Vec::new(),
            home: sciget_core::HomeMode::Persistent,
            cvmfs: sciget_core::CvmfsMode::default(),
            cvmfs_cache_limit_bytes: 0,
            env: std::collections::BTreeMap::new(),
        },
        stage: sciget_core::SessionStage::Preflight,
        error: sciget_core::SessionError {
            code: "pull_failed".into(),
            message: "network timeout".into(),
            phase: None,
            retryable: true,
            gpu_related: true,
        },
    };
    failed_s.update.in_place = UpdateInPlacePhase::Installing {
        version: "0.2.0".into(),
    };
    let effects = failed_s.dispatch(Event::RetryRequested {
        attempt: AttemptId(9),
        force_software_gpu: false,
    });
    assert!(
        effects.is_empty(),
        "RetryRequested must be refused while update is Installing"
    );
    assert!(matches!(failed_s.session, Session::Failed { .. }));

    let mut failed_rt = Runtime::new(failed_s, view, (980.0, 680.0), Env::new(false, 1.0));
    failed_rt.frame(0.0);
    for key in ["btn-retry-session", "btn-retry-software"] {
        let btn = failed_rt
            .elements()
            .into_iter()
            .find(|e| e.key.as_deref() == Some(key))
            .unwrap_or_else(|| panic!("{key} button exists"));
        assert!(btn.disabled, "{key} must be disabled while update is Installing");
    }
}

#[test]
fn t2_update_error_fallback_ticket_clearing_and_installed_relaunch() {
    use rune_update::machine::{Target as UpdaterTarget, View as UpdaterView};
    use rune_update::platform::{Platform as UpdaterPlatform, Report as UpdaterReport};
    use rune_update::service::{Snapshot as UpdaterSnapshot, UpdaterService};
    use sciget_adapters::InstallDeliveryMode;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::state::UpdateInPlacePhase;

    struct RejectingPlatform {
        fail_install: Arc<AtomicBool>,
    }

    impl UpdaterPlatform for RejectingPlatform {
        fn version(&self) -> &str {
            "0.1.0-alpha.5"
        }
        fn check(&self) -> Result<Option<UpdaterTarget>, String> {
            Ok(Some(UpdaterTarget::Restart("0.2.0".into())))
        }
        fn stage(&self, _report: UpdaterReport<'_>) -> Result<(), String> {
            Ok(())
        }
        fn install(&self) -> Result<(), String> {
            if self.fail_install.load(Ordering::Acquire) {
                Err("helper spawn denied by OS".into())
            } else {
                Ok(())
            }
        }
        fn relaunches(&self) -> bool {
            true
        }
    }

    // 1. Indeterminate download progress renders "Updating…" (not "Updating 0%").
    let mut s = AppState::default_for_scene();
    s.overlay = Overlay::Settings(SettingsTab::Updates);
    s.update.delivery_mode = InstallDeliveryMode::InPlaceManaged;
    let dl_indeterminate = UpdaterSnapshot {
        state: UpdaterView::Downloading("0.2.0".into()),
        progress: None,
        staging: Some("0.2.0".into()),
        version: "0.1.0-alpha.5".into(),
        channel: "stable".into(),
    };
    s.update
        .sync_from_service(&dl_indeterminate, None, None, Some("0.2.0"), None, false, false);
    assert_eq!(
        s.update.top_bar_badge_label().as_deref(),
        Some("Updating…"),
        "zero/unknown total bytes must show indeterminate label"
    );

    // 2. Security/verification failure (UpdaterView::Error) must NEVER degrade to manual download!
    let verify_err = UpdaterSnapshot {
        state: UpdaterView::Error("SHA-256 checksum mismatch".into()),
        progress: None,
        staging: None,
        version: "0.1.0-alpha.5".into(),
        channel: "stable".into(),
    };
    s.update
        .sync_from_service(&verify_err, None, None, Some("0.2.0"), None, false, true);
    assert_eq!(
        s.update.fallback_release_version, None,
        "verification failure must NEVER expose a manual fallback release link"
    );
    assert_eq!(s.update.offer, None);
    let mut verify_rt = Runtime::new(s.clone(), view, (980.0, 680.0), Env::new(false, 1.0));
    verify_rt.frame(0.0);
    assert!(
        verify_rt.find("btn-settings-open-update-url").is_none(),
        "Open Release Page button must NOT appear after a verification failure"
    );

    // 2b. Recoverable staging failure (routed by rune-update to DownloadRequired when
    // `stage_allows_external_fallback() == true`) DOES surface "Open Release Page".
    struct StageFailPlatform {
        allow_fallback: bool,
    }
    impl UpdaterPlatform for StageFailPlatform {
        fn version(&self) -> &str {
            "0.1.0-alpha.5"
        }
        fn check(&self) -> Result<Option<UpdaterTarget>, String> {
            Ok(Some(UpdaterTarget::Restart("0.2.0".into())))
        }
        fn stage(&self, _report: UpdaterReport<'_>) -> Result<(), String> {
            if self.allow_fallback {
                Err("tar unpack failed: disk full".into())
            } else {
                Err("SHA-256 signature verification failed".into())
            }
        }
        fn install(&self) -> Result<(), String> {
            Ok(())
        }
        fn fallback_download_url(&self) -> Option<String> {
            Some("https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0".into())
        }
        fn stage_allows_external_fallback(&self) -> bool {
            self.allow_fallback
        }
    }

    let cfg_stage = rune_update::config::UpdaterConfig::new("Sciget", "0.1.0-alpha.5");
    // 2b-i: Denied fallback (tampered archive) -> Error, no manual button.
    let deny_svc = UpdaterService::start(
        &cfg_stage,
        Box::new(|| Some(Arc::new(StageFailPlatform { allow_fallback: false }))),
        None,
        None,
        None,
        None,
    );
    let mut deny_s = AppState::default_for_scene();
    deny_s.overlay = Overlay::Settings(SettingsTab::Updates);
    deny_s.update.delivery_mode = InstallDeliveryMode::InPlaceManaged;
    deny_s.updater_service = Some(Rc::new(RefCell::new(deny_svc)));
    deny_s.trigger_update_check();
    let mut tx_stage = Tx::default();
    let deadline_deny = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline_deny {
        deny_s.poll_updater(&mut tx_stage);
        if matches!(deny_s.update.check, crate::state::UpdateCheckPhase::Error(_)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        matches!(deny_s.update.check, crate::state::UpdateCheckPhase::Error(_)),
        "tampered archive must end in Error"
    );
    assert_eq!(
        deny_s.update.fallback_release_version, None,
        "denied stage fallback must never populate fallback_release_version"
    );
    let mut deny_rt = Runtime::new(deny_s, view, (980.0, 680.0), Env::new(false, 1.0));
    deny_rt.frame(0.0);
    assert!(
        deny_rt.find("btn-settings-open-update-url").is_none(),
        "tampered archive must never render Open Release Page button"
    );

    // 2b-ii: Allowed fallback (recoverable disk/unpack error) -> DownloadRequired + button.
    let allow_svc = UpdaterService::start(
        &cfg_stage,
        Box::new(|| Some(Arc::new(StageFailPlatform { allow_fallback: true }))),
        None,
        None,
        None,
        None,
    );
    let mut allow_s = AppState::default_for_scene();
    allow_s.overlay = Overlay::Settings(SettingsTab::Updates);
    allow_s.update.delivery_mode = InstallDeliveryMode::InPlaceManaged;
    allow_s.updater_service = Some(Rc::new(RefCell::new(allow_svc)));
    allow_s.trigger_update_check();
    let deadline_allow = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline_allow {
        allow_s.poll_updater(&mut tx_stage);
        if allow_s.update.fallback_release_version.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        allow_s.update.fallback_release_version.as_deref(),
        Some("0.2.0"),
        "recoverable staging failure must degrade to DownloadRequired fallback"
    );
    let mut allow_rt = Runtime::new(allow_s, view, (980.0, 680.0), Env::new(false, 1.0));
    allow_rt.frame(0.0);
    assert!(
        allow_rt.find("btn-settings-open-update-url").is_some(),
        "Open Release Page fallback button must appear for recoverable staging failure"
    );

    // 3. Rollback/apply error persists ONLY for an unacknowledged scheduled `ReplacementCrashed`
    // quarantine of a SemVer-newer version on the same channel, and clears cleanly for:
    // (a) manual UpToDate check (staying cleared on subsequent scheduled checks),
    // (b) beta crash after switching to Stable,
    // (c) manual upgrade to a newer version (0.3.0 > crashed 0.2.0),
    // (d) non-crash MechanismBlocked failure, and
    // (e) staging a newer version (0.2.1 != 0.2.0).
    let quarantined_fa = rune_update::store::FailedApply {
        version: "0.2.0".into(),
        digest: Some("deadbeef".into()),
        count: 1,
        kind: rune_update::store::ApplyFailureKind::ReplacementCrashed,
    };
    let up_to_date = UpdaterSnapshot {
        state: UpdaterView::UpToDate,
        progress: None,
        staging: None,
        version: "0.1.0-alpha.5".into(),
        channel: "stable".into(),
    };
    s.update.apply_error = Some("v0.2.0 crashed on launch; rolled back".into());
    s.update.apply_error_version = None; // Simulates startup error before any version seen.
    s.update.sync_from_service(
        &up_to_date,
        None,
        None,
        None,
        Some(&quarantined_fa),
        false,
        false,
    );
    assert_eq!(
        s.update.apply_error.as_deref(),
        Some("v0.2.0 crashed on launch; rolled back"),
        "scheduled quarantined UpToDate must preserve rollback explanation instead of wiping it after 15s"
    );
    assert_eq!(
        s.update.apply_error_version.as_deref(),
        Some("0.2.0"),
        "failed_apply must populate apply_error_version even at startup"
    );
    match &s.update.check {
        crate::state::UpdateCheckPhase::UpToDate { detail } => {
            assert!(
                !detail.starts_with("You are up to date"),
                "quarantined rollback must not falsely say 'You are up to date', got: {detail}"
            );
            assert!(detail.contains("0.2.0"));
        }
        other => panic!("expected UpToDate detail with rollback notice, got {other:?}"),
    }

    // (a) Manual check returning UpToDate clears rollback notice AND stays cleared on next scheduled check.
    s.update.sync_from_service(
        &up_to_date,
        None,
        None,
        None,
        Some(&quarantined_fa),
        true,
        false,
    );
    assert_eq!(
        s.update.apply_error, None,
        "manual check returning UpToDate must clear rollback banner"
    );
    s.update.sync_from_service(
        &up_to_date,
        None,
        None,
        None,
        Some(&quarantined_fa),
        false,
        false,
    );
    assert_eq!(
        s.update.apply_error, None,
        "subsequent scheduled check must not resurrect an acknowledged rollback banner"
    );

    // (b) 0.2.0-beta.1 crash on Beta must NOT stick after switching to Stable while running 0.1.0.
    let mut beta_to_stable = AppState::default_for_scene();
    let beta_crash_fa = rune_update::store::FailedApply {
        version: "0.2.0-beta.1".into(),
        digest: Some("cafebabe".into()),
        count: 1,
        kind: rune_update::store::ApplyFailureKind::ReplacementCrashed,
    };
    let stable_010 = UpdaterSnapshot {
        state: UpdaterView::UpToDate,
        progress: None,
        staging: None,
        version: "0.1.0".into(),
        channel: "stable".into(),
    };
    beta_to_stable.update.sync_from_service(
        &stable_010,
        None,
        None,
        None,
        Some(&beta_crash_fa),
        false,
        false,
    );
    assert_eq!(
        beta_to_stable.update.apply_error, None,
        "prerelease Beta crash must not stick on post-0.1.0 Stable channel"
    );

    // (c) 0.2.0 crash must NOT stick after user manually installs 0.3.0 (> 0.2.0).
    let mut upgraded = AppState::default_for_scene();
    let running_030 = UpdaterSnapshot {
        state: UpdaterView::UpToDate,
        progress: None,
        staging: None,
        version: "0.3.0".into(),
        channel: "stable".into(),
    };
    upgraded.update.sync_from_service(
        &running_030,
        None,
        None,
        None,
        Some(&quarantined_fa),
        false,
        false,
    );
    assert_eq!(
        upgraded.update.apply_error, None,
        "older crashed 0.2.0 must not trigger rollback banner when running newer 0.3.0"
    );
    assert!(matches!(
        &upgraded.update.check,
        crate::state::UpdateCheckPhase::UpToDate { detail } if detail.starts_with("You are up to date (v0.3.0")
    ));

    // (d) MechanismBlocked (never started / never rolled back) must NOT claim "rolled back".
    let mut mech = AppState::default_for_scene();
    let mech_fa = rune_update::store::FailedApply {
        version: "0.2.0".into(),
        digest: Some("1234abcd".into()),
        count: 1,
        kind: rune_update::store::ApplyFailureKind::MechanismBlocked,
    };
    mech.update.sync_from_service(
        &up_to_date,
        None,
        None,
        None,
        Some(&mech_fa),
        false,
        false,
    );
    assert_eq!(
        mech.update.apply_error, None,
        "MechanismBlocked must never fabricate a 'failed to start and was rolled back' message"
    );

    // (e) Staging a newer version (0.2.1 != 0.2.0) clears the prior version's rollback error.
    s.update.apply_error = Some("v0.2.0 crashed on launch; rolled back".into());
    s.update.apply_error_version = Some("0.2.0".into());
    let newer_ready = UpdaterSnapshot {
        state: UpdaterView::Ready("0.2.1".into()),
        progress: None,
        staging: None,
        version: "0.1.0-alpha.5".into(),
        channel: "stable".into(),
    };
    s.update.sync_from_service(
        &newer_ready,
        None,
        None,
        Some("0.2.1"),
        Some(&quarantined_fa),
        false,
        false,
    );
    assert_eq!(
        s.update.apply_error, None,
        "staging a newer version must clear prior version's apply error"
    );

    // Genuine UpToDate (no quarantined FailedApply) clears stale apply_error.
    s.update.apply_error = Some("rollback triggered".into());
    s.update.apply_error_version = Some("0.2.1".into());
    s.update
        .sync_from_service(&up_to_date, None, None, None, None, false, false);
    assert_eq!(
        s.update.apply_error, None,
        "non-quarantined UpToDate must clear stale apply_error"
    );

    // 3b. Linux swap-aware relaunch path resolution against a real swapped directory.
    {
        use crate::state::resolve_linux_relaunch_exe;
        let tmp = std::env::temp_dir().join(format!(
            "sciget-relaunch-swap-{}",
            uuid::Uuid::new_v4()
        ));
        let root = tmp.join("root");
        let staged = tmp.join("staged");
        let old = tmp.join("old");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(staged.join("bin")).unwrap();
        let startup_bin = root.join("bin/sciget-app-v2");
        std::fs::write(&startup_bin, b"v1-binary").unwrap();
        std::fs::write(staged.join("bin/sciget-app-v2"), b"v2-binary").unwrap();

        // Simulate atomic directory swap + deletion of old directory:
        // `/proc/self/exe` now points at `<old>/bin/sciget-app-v2 (deleted)` while
        // `startup_bin` (`<root>/bin/sciget-app-v2`) points at the NEW v2 binary!
        std::fs::rename(&root, &old).unwrap();
        std::fs::rename(&staged, &root).unwrap();
        std::fs::remove_dir_all(&old).unwrap();
        let deleted_proc_exe = old.join("bin/sciget-app-v2 (deleted)");

        let resolved = resolve_linux_relaunch_exe(Some(&startup_bin), Some(&deleted_proc_exe))
            .expect("must resolve swapped startup_bin");
        assert_eq!(resolved, startup_bin);
        assert_eq!(
            std::fs::read(&resolved).unwrap(),
            b"v2-binary",
            "resolved Linux relaunch path must point to the swapped v2 binary"
        );
        assert!(
            resolve_linux_relaunch_exe(None, Some(&deleted_proc_exe)).is_err(),
            "deleted /proc/self/exe path without valid startup_exe must fail cleanly"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    // 4. Installed state does not enter stuck Installing on Restart click.
    s.update.in_place = UpdateInPlacePhase::Installed {
        version: "0.2.0".into(),
    };
    s.trigger_update_apply();
    assert_eq!(
        s.update.in_place,
        UpdateInPlacePhase::Installed {
            version: "0.2.0".into()
        },
        "Installed state must handle relaunch directly instead of sticking on Installing"
    );

    // 5. Real UpdaterService install rejection surfaces through pending_install_ticket (never silent).
    let cfg = rune_update::config::UpdaterConfig::new("Sciget", "0.1.0-alpha.5");
    let fail_flag = Arc::new(AtomicBool::new(true));
    let svc = UpdaterService::start(
        &cfg,
        Box::new(move || {
            Some(Arc::new(RejectingPlatform {
                fail_install: fail_flag,
            }))
        }),
        None,
        None,
        Some(Arc::new(|_attempt, respond| {
            respond(rune_update::service::QuitDecision::Approved);
        })),
        None,
    );
    let mut live_s = AppState::default_for_scene();
    live_s.updater_service = Some(Rc::new(RefCell::new(svc)));
    live_s.trigger_update_check();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut tx = Tx::default();
    while std::time::Instant::now() < deadline {
        live_s.poll_updater(&mut tx);
        if matches!(live_s.update.in_place, UpdateInPlacePhase::Ready { .. }) {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        live_s.update.in_place,
        UpdateInPlacePhase::Ready {
            version: "0.2.0".into()
        }
    );
    live_s.trigger_update_apply_with_tx(&mut tx);
    let deadline2 = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline2 {
        live_s.poll_updater(&mut tx);
        if live_s.update.apply_error.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        live_s
            .update
            .apply_error
            .as_deref()
            .is_some_and(|m| m.contains("helper spawn denied")),
        "install failure must surface via ticket answer into update.apply_error, got: {:?}",
        live_s.update.apply_error
    );
    assert_eq!(
        live_s.update.in_place,
        UpdateInPlacePhase::Ready {
            version: "0.2.0".into()
        },
        "failed install must recover back to Ready rather than sticking in Installing"
    );

    // 6. Disabled UpdaterService manual check resolves immediately without sticking on Checking.
    let disabled_svc = UpdaterService::start(&cfg, Box::new(|| None), None, None, None, None);
    let mut dis_s = AppState::default_for_scene();
    dis_s.updater_service = Some(Rc::new(RefCell::new(disabled_svc)));
    let deadline3 = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline3 {
        dis_s.poll_updater(&mut tx);
        if dis_s
            .updater_service
            .as_ref()
            .unwrap()
            .borrow()
            .snapshot()
            .state
            == UpdaterView::Disabled
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    dis_s.trigger_update_check();
    assert!(
        !dis_s.update.is_checking(),
        "manual check on disabled UpdaterService must not stick on Checking"
    );
}

#[test]
fn t2_switching_update_channel_clears_stale_offers_downloads_and_invalidates_inflight_requests() {
    use sciget_adapters::{PersistedUpdateSequence, UPDATE_CHANNEL, UPDATE_CHANNEL_BETA};
    use sciget_core::UpdateChannel;

    use crate::state::{UpdateCheckPhase, UpdateDownloadPhase, VerifiedUpdateOffer};

    let mut s = AppState::default_for_scene();
    // Unset channel follows build default without writing an explicit pin on unrelated saves.
    assert_eq!(s.settings.update_channel, None);
    let mut tx = Tx::default();
    s.set_theme_with_tx(ThemeMode::Dark, &mut tx);
    let saved_after_theme: sciget_core::Settings = serde_json::from_str(
        &s.prefs
            .borrow()
            .get::<String>("settings_v1")
            .expect("settings_v1 persisted after theme change"),
    )
    .unwrap();
    assert_eq!(
        saved_after_theme.update_channel, None,
        "unrelated settings save must NOT lock in the build default channel"
    );

    // Explicitly clicking the channel that already matches the build default MUST persist `Some(ch)`.
    s.overlay = Overlay::Settings(SettingsTab::Updates);
    let mut pin_rt = Runtime::new(s, view, (980.0, 680.0), Env::new(false, 1.0));
    pin_rt.frame(0.0);
    let default_ch = UpdateChannel::default_for_build();
    let default_btn = match default_ch {
        UpdateChannel::Stable => "btn-settings-channel-stable",
        UpdateChannel::Beta => "btn-settings-channel-beta",
    };
    click_key(&mut pin_rt, default_btn, 0.05);
    assert_eq!(pin_rt.state.settings.update_channel, Some(default_ch));
    let saved_after_pin: sciget_core::Settings = serde_json::from_str(
        &pin_rt
            .state
            .prefs
            .borrow()
            .get::<String>("settings_v1")
            .expect("settings_v1 written on explicit channel click"),
    )
    .unwrap();
    assert_eq!(
        saved_after_pin.update_channel,
        Some(default_ch),
        "explicitly clicking current default channel must persist Some(channel)"
    );

    // Now start from explicit Beta with an active offer + download, and switch to Stable.
    pin_rt.update(|st: &mut AppState, _| {
        st.settings.update_channel = Some(UpdateChannel::Beta);
        let beta_offer = VerifiedUpdateOffer {
            channel: UpdateChannel::Beta,
            version: "0.2.0-beta.1".into(),
            release_page_url:
                "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0-beta.1".into(),
            download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0-beta.1/Sciget-linux-x86_64.tar.zst"
                .into(),
            sha256_hex: "b".repeat(64),
            size: 42_000_000,
        };
        st.update.apply_offer(beta_offer.clone());
        assert!(
            st.update
                .apply_download_complete(&beta_offer, "/tmp/sciget-beta-archive.tar.zst".into())
        );
    });
    pin_rt.frame(0.1);
    let prev_check_req = pin_rt.state.update_check_req_id;
    let prev_dl_req = pin_rt.state.update_download_req_id;

    // Click "Stable" in Settings -> Updates.
    click_key(&mut pin_rt, "btn-settings-channel-stable", 0.2);
    assert_eq!(
        pin_rt.state.settings.update_channel,
        Some(UpdateChannel::Stable)
    );
    assert_eq!(
        pin_rt.state.settings.effective_update_channel(),
        UpdateChannel::Stable
    );
    assert!(
        pin_rt.state.update.offer.is_none(),
        "stale beta offer must be cleared on channel switch"
    );
    assert_eq!(
        pin_rt.state.update.download,
        UpdateDownloadPhase::Idle,
        "stale beta download must be cleared on channel switch"
    );
    assert_ne!(
        pin_rt.state.update_check_req_id, prev_check_req,
        "in-flight check req_id must advance on channel switch"
    );
    assert_ne!(
        pin_rt.state.update_download_req_id, prev_dl_req,
        "in-flight download req_id must advance on channel switch"
    );
    assert!(
        matches!(pin_rt.state.update.check, UpdateCheckPhase::UpToDate { ref detail } if detail.contains("Stable")),
        "channel switch must trigger a fresh check on the Stable channel, got {:?}",
        pin_rt.state.update.check
    );
    let saved_stable: sciget_core::Settings = serde_json::from_str(
        &pin_rt
            .state
            .prefs
            .borrow()
            .get::<String>("settings_v1")
            .expect("settings_v1 persisted on switch to Stable"),
    )
    .unwrap();
    assert_eq!(saved_stable.update_channel, Some(UpdateChannel::Stable));

    // Clicking "Stable" again is a no-op (does not disturb a subsequent Stable offer).
    let stable_offer = VerifiedUpdateOffer {
        channel: UpdateChannel::Stable,
        version: "0.2.0".into(),
        release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0".into(),
        download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst".into(),
        sha256_hex: "a".repeat(64),
        size: 50_000_000,
    };
    pin_rt.update(|st: &mut AppState, _| st.update.apply_offer(stable_offer.clone()));
    pin_rt.frame(0.3);
    click_key(&mut pin_rt, "btn-settings-channel-stable", 0.4);
    assert_eq!(pin_rt.state.update.offer.as_ref(), Some(&stable_offer));

    // Switching back to Beta clears the Stable offer and checks Beta.
    click_key(&mut pin_rt, "btn-settings-channel-beta", 0.5);
    assert_eq!(
        pin_rt.state.settings.update_channel,
        Some(UpdateChannel::Beta)
    );
    assert!(pin_rt.state.update.offer.is_none());
    assert!(
        matches!(pin_rt.state.update.check, UpdateCheckPhase::UpToDate { ref detail } if detail.contains("Beta")),
        "switching to Beta must trigger a fresh check on Beta, got {:?}",
        pin_rt.state.update.check
    );

    // Startup persistence reload (`load_persisted_state_from_prefs`) MUST load BOTH Stable and
    // Beta watermarks, restore explicit `update_channel`, and reject mismatched channel entries.
    let mut seeded_prefs = rune::prefs::Prefs::memory();
    let stable_seq = PersistedUpdateSequence {
        channel: UPDATE_CHANNEL.into(),
        last_sequence: 11,
        last_digest: "sha256:stable11".into(),
    };
    let beta_seq = PersistedUpdateSequence {
        channel: UPDATE_CHANNEL_BETA.into(),
        last_sequence: 77,
        last_digest: "sha256:beta77".into(),
    };
    let saved_settings = sciget_core::Settings {
        update_channel: Some(UpdateChannel::Beta),
        ..sciget_core::Settings::default()
    };
    seeded_prefs
        .set("settings_v1", &serde_json::to_string(&saved_settings).unwrap())
        .unwrap();
    seeded_prefs
        .set(
            "update_sequence_v1",
            &serde_json::to_string(&stable_seq).unwrap(),
        )
        .unwrap();
    seeded_prefs
        .set(
            "update_sequence_beta_v1",
            &serde_json::to_string(&beta_seq).unwrap(),
        )
        .unwrap();

    let mut reloaded = AppState::default_for_scene();
    reloaded.load_persisted_state_from_prefs(&mut seeded_prefs, &mut tx);
    assert_eq!(reloaded.settings.update_channel, Some(UpdateChannel::Beta));
    assert_eq!(
        reloaded.update_sequence_for(UpdateChannel::Stable),
        Some(&stable_seq),
        "startup must load Stable watermark from update_sequence_v1"
    );
    assert_eq!(
        reloaded.update_sequence_for(UpdateChannel::Beta),
        Some(&beta_seq),
        "startup must load Beta watermark from update_sequence_beta_v1"
    );

    // Mismatched channel stored inside update_sequence_beta_v1 must be ignored at startup.
    let mut bad_prefs = rune::prefs::Prefs::memory();
    bad_prefs
        .set(
            "update_sequence_beta_v1",
            &serde_json::to_string(&stable_seq).unwrap(),
        )
        .unwrap();
    let mut clean_state = AppState::default_for_scene();
    clean_state.load_persisted_state_from_prefs(&mut bad_prefs, &mut tx);
    assert_eq!(clean_state.update_sequence_for(UpdateChannel::Beta), None);

    // `prepare_update_check()` MUST pass the active channel's watermark (never Stable's for Beta!).
    let beta_req = reloaded
        .prepare_update_check()
        .expect("prepare beta check");
    assert_eq!(beta_req.channel, UpdateChannel::Beta);
    assert_eq!(beta_req.previous_sequence, Some(beta_seq.clone()));

    // Stale/wrong-channel check and download results MUST be dropped (including A -> B -> A race!).
    let beta_offer = VerifiedUpdateOffer {
        channel: UpdateChannel::Beta,
        version: "0.2.0-beta.2".into(),
        release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0-beta.2"
            .into(),
        download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0-beta.2/Sciget-linux-x86_64.tar.zst"
            .into(),
        sha256_hex: "c".repeat(64),
        size: 40_000_000,
    };
    // Wrong channel even with matching req_id is rejected:
    assert!(!reloaded.apply_update_check_available(
        beta_req.req_id,
        stable_offer.clone(),
        None
    ));
    assert!(!reloaded.apply_update_check_error(
        beta_req.req_id,
        UpdateChannel::Stable,
        "wrong channel err".into()
    ));
    assert!(reloaded.update.offer.is_none());

    // Switch Beta -> Stable -> Beta (A -> B -> A): old `beta_req.req_id` must be dropped!
    reloaded.set_update_channel(UpdateChannel::Stable);
    reloaded.update.check = UpdateCheckPhase::Idle;
    let stable_req = reloaded
        .prepare_update_check()
        .expect("prepare stable check");
    assert_eq!(stable_req.channel, UpdateChannel::Stable);
    assert_eq!(stable_req.previous_sequence, Some(stable_seq));

    reloaded.set_update_channel(UpdateChannel::Beta);
    assert!(!reloaded.apply_update_check_available(
        beta_req.req_id,
        beta_offer.clone(),
        None
    ));
    assert!(!reloaded.apply_update_check_up_to_date(
        beta_req.req_id,
        UpdateChannel::Beta,
        "0.1.0-alpha.5",
        None
    ));
    assert!(!reloaded.apply_update_check_error(
        beta_req.req_id,
        UpdateChannel::Beta,
        "stale error".into()
    ));
    assert!(!reloaded.apply_update_check_unconfigured(beta_req.req_id, UpdateChannel::Beta));
    assert!(reloaded.update.offer.is_none());

    // Current req_id + matching channel applies cleanly; stale download req_id is dropped!
    let fresh_beta_req_id = reloaded.update_check_req_id;
    assert!(reloaded.apply_update_check_available(
        fresh_beta_req_id,
        beta_offer.clone(),
        None
    ));
    assert_eq!(reloaded.update.offer.as_ref(), Some(&beta_offer));

    let stale_dl_req = reloaded.update_download_req_id;
    reloaded.update_download_req_id = stale_dl_req.wrapping_add(1);
    let active_dl_req = reloaded.update_download_req_id;
    assert!(!reloaded.apply_update_download_progress(stale_dl_req, &beta_offer, 10, 100));
    assert!(!reloaded.apply_update_download_complete_guarded(
        stale_dl_req,
        &beta_offer,
        "/tmp/stale.tar.zst".into()
    ));
    assert!(!reloaded.apply_update_download_error(
        stale_dl_req,
        &beta_offer,
        "Failed",
        "stale err".into()
    ));
    assert!(reloaded.apply_update_download_progress(active_dl_req, &beta_offer, 50, 100));
    assert!(reloaded.apply_update_download_complete_guarded(
        active_dl_req,
        &beta_offer,
        "/tmp/valid.tar.zst".into()
    ));

    // `reset_settings()` when active channel differs from build default MUST clear stale offers &
    // downloads, advance BOTH check & download request IDs, and trigger a fresh check!
    let other_ch = match UpdateChannel::default_for_build() {
        UpdateChannel::Beta => UpdateChannel::Stable,
        UpdateChannel::Stable => UpdateChannel::Beta,
    };
    reloaded.set_update_channel(other_ch);
    let other_offer = VerifiedUpdateOffer {
        channel: other_ch,
        version: "0.9.0".into(),
        release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.9.0".into(),
        download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.9.0/Sciget-linux-x86_64.tar.zst"
            .into(),
        sha256_hex: "d".repeat(64),
        size: 10_000_000,
    };
    reloaded.update.apply_offer(other_offer.clone());
    assert!(
        reloaded
            .update
            .apply_download_complete(&other_offer, "/tmp/other.tar.zst".into())
    );
    let pre_reset_check_req = reloaded.update_check_req_id;
    let pre_reset_dl_req = reloaded.update_download_req_id;

    reloaded.reset_settings();
    assert_eq!(reloaded.settings.update_channel, None);
    assert_eq!(
        reloaded.settings.effective_update_channel(),
        UpdateChannel::default_for_build()
    );
    assert!(reloaded.update.offer.is_none());
    assert_eq!(reloaded.update.download, UpdateDownloadPhase::Idle);
    assert_ne!(reloaded.update_check_req_id, pre_reset_check_req);
    assert_ne!(reloaded.update_download_req_id, pre_reset_dl_req);
    assert!(matches!(
        reloaded.update.check,
        UpdateCheckPhase::UpToDate { ref detail } if detail.contains(UpdateChannel::default_for_build().label())
    ));

    // Runner's feed URL resolver must route Stable and Beta to their respective rolling feeds.
    if std::env::var_os("SCIGET_UPDATE_FEED_URL").is_none()
        && std::env::var_os("SCIGET_UPDATE_FEED_URL_STABLE").is_none()
        && std::env::var_os("SCIGET_UPDATE_FEED_URL_BETA").is_none()
    {
        let stable_feed = crate::runner::update_check_feed_url(UpdateChannel::Stable);
        let beta_feed = crate::runner::update_check_feed_url(UpdateChannel::Beta);
        assert!(stable_feed.ends_with("/update-feed/latest.json"));
        assert!(beta_feed.ends_with("/update-feed-beta/latest.json"));
        assert_ne!(stable_feed, beta_feed);
    }

    // If a previous settings save failed (`last_settings_save_ok == false`), clicking the same
    // channel button again retries persistence instead of returning early.
    let mut retry_state = AppState::default_for_scene();
    retry_state.set_update_channel(UpdateChannel::Stable);
    assert!(!retry_state.last_settings_save_ok, "memory prefs reports non-durable save");
    let durable_app_id = format!("org.sciget.desktop.retry.{}", uuid::Uuid::new_v4().simple());
    let durable_prefs = rune::prefs::Prefs::open(&durable_app_id);
    if durable_prefs.is_persistent() {
        *retry_state.prefs.borrow_mut() = durable_prefs;
        retry_state.set_update_channel(UpdateChannel::Stable);
        assert!(
            retry_state.last_settings_save_ok,
            "clicking same channel after failed save must retry durable persistence"
        );
    }
}
