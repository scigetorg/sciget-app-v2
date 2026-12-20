//! Executes `sciget_core::Effect` variants on dedicated OS worker threads
//! and feeds resulting `sciget_core::Event`s (and connected Option 5A Glass streams)
//! back onto the UI thread (`AppHandle::update`) or a test channel sink.

use std::fmt;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rune::AppHandle;
use sciget_adapters::{
    BuiltinVmAdapter, BuiltinVmDiagnostics, CatalogStore, PersistedUpdateSequence,
    PreflightOutcome, PullOutcome, ShutdownOutcome, StartOutcome, UPDATE_CHANNEL,
    UpdateCheckOutcome, check_for_updates, configured_update_feed_url, configured_update_pubkeys,
    current_target_key, default_update_download_dir, detect_nfs_on_linux, detect_shared_host,
    download_and_verify_update, expand_storage_dir, fetch_release_tags, probe_container_engine,
    start_container, stop_owned_container, wait_for_jupyter_ready,
};
use sciget_core::container::{ContainerEngine, ContainerLaunchPlan, resolve_container_name};
use sciget_core::{
    AttemptId, Availability, BackendCapabilities, BackendKind, BlockCode, BootPhase, Catalog,
    DesktopSurfaceState, Effect, Event, GpuOutcome, JupyterWindowState, PullProgress,
    RunningSession, SecretToken, SessionError,
};
use sciget_ndappx::TcpGlassClient;
use semver::Version;

use crate::state::{AppState, BackendStatus, UpdateUiStatus};

/// Destination for events and connected Glass streams emitted by background `EffectRunner` workers.
pub trait EventSink: Send + Sync + 'static {
    fn emit(&self, event: Event, log_line: Option<String>);
    fn on_glass_stream_connected(
        &self,
        attempt: AttemptId,
        vm_id: String,
        client: TcpGlassClient,
    );
}

/// Production `EventSink` delivering events onto Rune's UI thread via `AppHandle::update`.
pub struct AppHandleSink {
    handle: AppHandle<AppState>,
}

impl fmt::Debug for AppHandleSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppHandleSink").finish_non_exhaustive()
    }
}

impl AppHandleSink {
    pub fn new(handle: AppHandle<AppState>) -> Self {
        Self { handle }
    }
}

impl EventSink for AppHandleSink {
    fn emit(&self, event: Event, log_line: Option<String>) {
        self.handle.update(move |state, tx| {
            if let Some(line) = log_line {
                state.push_log(line);
            }
            state.dispatch_with_tx(event, tx);
        });
    }

    fn on_glass_stream_connected(
        &self,
        attempt: AttemptId,
        vm_id: String,
        client: TcpGlassClient,
    ) {
        self.handle.update(move |state, tx| {
            state.attach_glass_stream(attempt, &vm_id, client, tx);
        });
    }
}

#[derive(Debug, Clone)]
struct ActiveContainer {
    engine: ContainerEngine,
    session_id: String,
}

/// Executes background backend effects on dedicated OS worker threads while tracking the
/// active `AttemptId` so stale/cancelled pollers exit promptly and never emit stale errors.
pub struct EffectRunner {
    vm: Arc<BuiltinVmAdapter>,
    sink: Arc<dyn EventSink>,
    active_attempt: Arc<AtomicU64>,
    active_container: Arc<Mutex<Option<ActiveContainer>>>,
}

impl fmt::Debug for EffectRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EffectRunner")
            .field("active_attempt", &self.active_attempt.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl EffectRunner {
    pub fn new(vm: Arc<BuiltinVmAdapter>, sink: Arc<dyn EventSink>) -> Self {
        Self {
            vm,
            sink,
            active_attempt: Arc::new(AtomicU64::new(0)),
            active_container: Arc::new(Mutex::new(None)),
        }
    }

    pub fn diagnostics(&self) -> BuiltinVmDiagnostics {
        self.vm.diagnostics()
    }

    pub fn has_active_supervisor(&self) -> bool {
        self.vm.has_active_supervisor()
    }

    pub fn force_drop_supervisor(&self) {
        self.active_attempt.store(0, Ordering::Release);
        self.vm.force_drop_supervisor();
        if let Some(c) = self
            .active_container
            .lock()
            .ok()
            .and_then(|mut g| g.take())
        {
            let _ = stop_owned_container(c.engine, &c.session_id, 10);
        }
    }

    /// Executes all background-thread `Effect`s in `effects`.
    /// UI-thread effects (`OpenJupyterWindow`, `CloseJupyterWindow`, `NotifySessionReady`,
    /// `FinishAppQuit`) are handled directly by `AppState::dispatch_with_tx`.
    pub fn execute_background(&self, effects: &[Effect]) {
        for effect in effects {
            match effect {
                Effect::RunPreflight { spec, attempt } => {
                    self.active_attempt.store(attempt.0, Ordering::Release);
                    let spec = spec.clone();
                    let attempt = *attempt;
                    let vm = Arc::clone(&self.vm);
                    let sink = Arc::clone(&self.sink);
                    let active = Arc::clone(&self.active_attempt);
                    spawn_worker("sciget-preflight", move || {
                        let is_cancelled = || active.load(Ordering::Acquire) != attempt.0;
                        match spec.backend {
                            BackendKind::BuiltinVm => match vm.preflight(is_cancelled) {
                                PreflightOutcome::Passed { info, backend } => {
                                    if is_cancelled() {
                                        return;
                                    }
                                    let glass_note = if info.capabilities.glass_stream {
                                        "integrated Glass stream"
                                    } else {
                                        "legacy Glass"
                                    };
                                    sink.emit(
                                        Event::PreflightPassed { attempt },
                                        Some(format!(
                                            "Preflight passed: NeurodeskAppX {} ({backend}, {glass_note})",
                                            info.version
                                        )),
                                    );
                                }
                                PreflightOutcome::Cancelled => {}
                                PreflightOutcome::Failed(error) => {
                                    if is_cancelled() {
                                        return;
                                    }
                                    let line = format!(
                                        "Preflight failed [{}]: {}",
                                        error.code, error.message
                                    );
                                    sink.emit(Event::Failed { attempt, error }, Some(line));
                                }
                                PreflightOutcome::BackendExited(diagnostic) => {
                                    if is_cancelled() {
                                        return;
                                    }
                                    sink.emit(
                                        Event::BackendExitedUnexpectedly {
                                            attempt,
                                            diagnostic: diagnostic.clone(),
                                        },
                                        Some(diagnostic),
                                    );
                                }
                            },
                            BackendKind::Docker | BackendKind::Podman => {
                                let avail = probe_container_engine(spec.backend);
                                if is_cancelled() {
                                    return;
                                }
                                match avail {
                                    Availability::Ready => {
                                        sink.emit(
                                            Event::PreflightPassed { attempt },
                                            Some(format!(
                                                "Preflight passed: {} daemon reachable",
                                                spec.backend.label()
                                            )),
                                        );
                                    }
                                    Availability::Blocked { code, hint } => {
                                        let code_str = format!("{code:?}");
                                        sink.emit(
                                            Event::Failed {
                                                attempt,
                                                error: SessionError {
                                                    code: code_str.clone(),
                                                    message: hint.clone(),
                                                    phase: Some("preflight".into()),
                                                    retryable: true,
                                                    gpu_related: false,
                                                },
                                            },
                                            Some(format!("Preflight failed [{code_str}]: {hint}")),
                                        );
                                    }
                                }
                            }
                        }
                    });
                }

                Effect::PullImage { spec, attempt } => {
                    let spec = spec.clone();
                    let attempt = *attempt;
                    let vm = Arc::clone(&self.vm);
                    let sink = Arc::clone(&self.sink);
                    let active = Arc::clone(&self.active_attempt);
                    spawn_worker("sciget-pull", move || {
                        let is_cancelled = || active.load(Ordering::Acquire) != attempt.0;
                        match spec.backend {
                            BackendKind::BuiltinVm => {
                                let outcome = vm.pull_image(&spec, is_cancelled, |progress| {
                                    if !is_cancelled() {
                                        sink.emit(Event::PullProgress { attempt, progress }, None);
                                    }
                                });
                                if is_cancelled() {
                                    return;
                                }
                                match outcome {
                                    PullOutcome::Ready(image_id) => {
                                        sink.emit(
                                            Event::ImageReady {
                                                attempt,
                                                image_id: image_id.clone(),
                                            },
                                            Some(format!("Image ready: {image_id}")),
                                        );
                                    }
                                    PullOutcome::Cancelled => {}
                                    PullOutcome::Failed(error) => {
                                        let line = format!(
                                            "Image pull failed [{}]: {}",
                                            error.code, error.message
                                        );
                                        sink.emit(Event::Failed { attempt, error }, Some(line));
                                    }
                                    PullOutcome::BackendExited(diagnostic) => {
                                        sink.emit(
                                            Event::BackendExitedUnexpectedly {
                                                attempt,
                                                diagnostic: diagnostic.clone(),
                                            },
                                            Some(diagnostic),
                                        );
                                    }
                                }
                            }
                            BackendKind::Docker | BackendKind::Podman => {
                                let engine = to_container_engine(spec.backend);
                                if is_cancelled() {
                                    return;
                                }
                                sink.emit(
                                    Event::PullProgress {
                                        attempt,
                                        progress: PullProgress {
                                            phase: format!(
                                                "Pulling {} via {}",
                                                spec.image,
                                                engine.executable()
                                            ),
                                            ..Default::default()
                                        },
                                    },
                                    Some(format!(
                                        "Running `{} pull {}`",
                                        engine.executable(),
                                        spec.image
                                    )),
                                );
                                let res = Command::new(engine.executable())
                                    .args(["pull", &spec.image])
                                    .output();
                                if is_cancelled() {
                                    return;
                                }
                                match res {
                                    Ok(out) if out.status.success() => {
                                        sink.emit(
                                            Event::ImageReady {
                                                attempt,
                                                image_id: spec.image.clone(),
                                            },
                                            Some(format!("Container image ready: {}", spec.image)),
                                        );
                                    }
                                    Ok(out) => {
                                        let stderr =
                                            String::from_utf8_lossy(&out.stderr).trim().to_owned();
                                        let message = if stderr.is_empty() {
                                            format!(
                                                "{} pull exited with {}",
                                                engine.executable(),
                                                out.status
                                            )
                                        } else {
                                            stderr
                                        };
                                        sink.emit(
                                            Event::Failed {
                                                attempt,
                                                error: SessionError {
                                                    code: "container_pull_failed".into(),
                                                    message: message.clone(),
                                                    phase: Some("pulling".into()),
                                                    retryable: true,
                                                    gpu_related: false,
                                                },
                                            },
                                            Some(format!("Image pull failed: {message}")),
                                        );
                                    }
                                    Err(err) => {
                                        let message = format!(
                                            "Failed to invoke {}: {err}",
                                            engine.executable()
                                        );
                                        sink.emit(
                                            Event::Failed {
                                                attempt,
                                                error: SessionError {
                                                    code: "container_exec_failed".into(),
                                                    message: message.clone(),
                                                    phase: Some("pulling".into()),
                                                    retryable: true,
                                                    gpu_related: false,
                                                },
                                            },
                                            Some(message),
                                        );
                                    }
                                }
                            }
                        }
                    });
                }

                Effect::StartSession {
                    spec,
                    attempt,
                    image_id,
                } => {
                    let spec = spec.clone();
                    let attempt = *attempt;
                    let image_id = image_id.clone();
                    let vm = Arc::clone(&self.vm);
                    let sink = Arc::clone(&self.sink);
                    let active = Arc::clone(&self.active_attempt);
                    let active_container = Arc::clone(&self.active_container);
                    spawn_worker("sciget-boot", move || {
                        let is_cancelled = || active.load(Ordering::Acquire) != attempt.0;
                        match spec.backend {
                            BackendKind::BuiltinVm => {
                                let outcome =
                                    vm.start_session(&spec, &image_id, is_cancelled, |phase| {
                                        if !is_cancelled() {
                                            let label = phase.label().to_owned();
                                            sink.emit(
                                                Event::BootPhaseChanged { attempt, phase },
                                                Some(format!("Boot phase: {label}")),
                                            );
                                        }
                                    });
                                if is_cancelled() {
                                    return;
                                }
                                match outcome {
                                    StartOutcome::Ready(running) => {
                                        let vm_id = running.vm_or_container_id.clone();
                                        sink.emit(
                                            Event::SessionReady { attempt, running },
                                            Some(format!("Session {vm_id} is ready")),
                                        );
                                        // Watch for unexpected sidecar exit while `Running`.
                                        let watch_vm = Arc::clone(&vm);
                                        let watch_sink = Arc::clone(&sink);
                                        let watch_active = Arc::clone(&active);
                                        spawn_worker("sciget-vm-watch", move || {
                                            while watch_active.load(Ordering::Acquire) == attempt.0
                                            {
                                                if let Some(diag) = watch_vm.check_child_exited() {
                                                    if watch_active.load(Ordering::Acquire)
                                                        == attempt.0
                                                    {
                                                        watch_sink.emit(
                                                            Event::BackendExitedUnexpectedly {
                                                                attempt,
                                                                diagnostic: diag.clone(),
                                                            },
                                                            Some(diag),
                                                        );
                                                    }
                                                    break;
                                                }
                                                thread::sleep(Duration::from_millis(100));
                                            }
                                        });
                                    }
                                    StartOutcome::Cancelled => {}
                                    StartOutcome::Failed(error) => {
                                        let line = format!(
                                            "VM boot failed [{}]: {}",
                                            error.code, error.message
                                        );
                                        sink.emit(Event::Failed { attempt, error }, Some(line));
                                    }
                                    StartOutcome::BackendExited(diagnostic) => {
                                        sink.emit(
                                            Event::BackendExitedUnexpectedly {
                                                attempt,
                                                diagnostic: diagnostic.clone(),
                                            },
                                            Some(diagnostic),
                                        );
                                    }
                                }
                            }
                            BackendKind::Docker | BackendKind::Podman => {
                                start_container_session(
                                    &spec,
                                    attempt,
                                    &image_id,
                                    &active,
                                    &active_container,
                                    &sink,
                                );
                            }
                        }
                    });
                }

                Effect::OpenDesktop {
                    attempt,
                    vm_id,
                    focus_if_open,
                } => {
                    let attempt = *attempt;
                    let vm_id = vm_id.clone();
                    let focus_if_open = *focus_if_open;
                    let vm = Arc::clone(&self.vm);
                    let sink = Arc::clone(&self.sink);
                    let active = Arc::clone(&self.active_attempt);
                    spawn_worker("sciget-desktop", move || {
                        if active.load(Ordering::Acquire) != attempt.0 {
                            return;
                        }
                        if vm.supports_glass_stream() {
                            match vm.open_glass_stream(&vm_id) {
                                Ok(client) => {
                                    if active.load(Ordering::Acquire) == attempt.0 {
                                        sink.on_glass_stream_connected(attempt, vm_id, client);
                                    }
                                    return;
                                }
                                Err(stream_err) => {
                                    log::warn!(
                                        "Option 5A Glass stream failed ({stream_err}); falling back to /v1/vms/{vm_id}/glass"
                                    );
                                }
                            }
                        }
                        if active.load(Ordering::Acquire) != attempt.0 {
                            return;
                        }
                        match vm.open_desktop(&vm_id, focus_if_open) {
                            Ok(()) => {
                                if active.load(Ordering::Acquire) == attempt.0 {
                                    sink.emit(
                                        Event::DesktopOpened { attempt },
                                        Some(format!("Integrated desktop ready for {vm_id}")),
                                    );
                                }
                            }
                            Err(message) => {
                                if active.load(Ordering::Acquire) == attempt.0 {
                                    sink.emit(
                                        Event::DesktopFailed {
                                            attempt,
                                            message: message.clone(),
                                        },
                                        Some(format!("Could not open desktop: {message}")),
                                    );
                                }
                            }
                        }
                    });
                }

                Effect::ShutdownBackend {
                    attempt,
                    timeout_seconds,
                    ..
                } => {
                    // Mark attempt inactive immediately so any in-flight preflight/pull/boot
                    // pollers and the running exit-watcher stop without emitting stale errors.
                    self.active_attempt.store(0, Ordering::Release);
                    let attempt = *attempt;
                    let timeout_seconds = *timeout_seconds;
                    let vm = Arc::clone(&self.vm);
                    let sink = Arc::clone(&self.sink);
                    let active_container = Arc::clone(&self.active_container);
                    spawn_worker("sciget-shutdown", move || {
                        if let Some(c) = active_container
                            .lock()
                            .ok()
                            .and_then(|mut g| g.take())
                        {
                            match stop_owned_container(c.engine, &c.session_id, timeout_seconds) {
                                Ok(()) => sink.emit(
                                    Event::Stopped { attempt },
                                    Some(format!("Stopped {} container cleanly", c.engine.executable())),
                                ),
                                Err(err) => sink.emit(
                                    Event::Stopped { attempt },
                                    Some(format!("Container stop finished with warning: {err}")),
                                ),
                            }
                            return;
                        }
                        match vm.shutdown(timeout_seconds) {
                            ShutdownOutcome::Stopped => sink.emit(
                                Event::Stopped { attempt },
                                Some("Backend stopped cleanly".into()),
                            ),
                            ShutdownOutcome::TimedOut504 => sink.emit(
                                Event::ShutdownTimedOut { attempt },
                                Some(format!(
                                    "Shutdown timed out after {timeout_seconds}s (HTTP 504); retrying"
                                )),
                            ),
                        }
                    });
                }

                Effect::OpenJupyterWindow { .. }
                | Effect::CloseJupyterWindow
                | Effect::NotifySessionReady { .. }
                | Effect::FinishAppQuit => {}
            }
        }
    }
}

fn to_container_engine(kind: BackendKind) -> ContainerEngine {
    match kind {
        BackendKind::Podman => ContainerEngine::Podman,
        BackendKind::Docker | BackendKind::BuiltinVm => ContainerEngine::Docker,
    }
}

fn current_user_key() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "user".into())
}

fn allocate_loopback_port() -> Result<u16, String> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("failed to allocate local port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed to inspect local port: {e}"))?
        .port();
    Ok(port)
}

fn start_container_session(
    spec: &sciget_core::LaunchSpec,
    attempt: AttemptId,
    image_id: &str,
    active: &Arc<AtomicU64>,
    active_container: &Arc<Mutex<Option<ActiveContainer>>>,
    sink: &Arc<dyn EventSink>,
) {
    let engine = to_container_engine(spec.backend);
    let storage_host_path = expand_storage_dir(&spec.storage_dir);
    let _ = std::fs::create_dir_all(&storage_host_path);

    if detect_nfs_on_linux(&PathBuf::from(&storage_host_path)).is_some() {
        sink.emit(
            Event::BootPhaseChanged {
                attempt,
                phase: BootPhase::StartingVm,
            },
            Some(format!(
                "Warning: storage directory {storage_host_path} is on an NFS mount; container performance or locking may be affected"
            )),
        );
    }

    let host_port = match allocate_loopback_port() {
        Ok(p) => p,
        Err(message) => {
            sink.emit(
                Event::Failed {
                    attempt,
                    error: SessionError {
                        code: "port_allocation_failed".into(),
                        message: message.clone(),
                        phase: Some("booting".into()),
                        retryable: true,
                        gpu_related: false,
                    },
                },
                Some(message),
            );
            return;
        }
    };

    let user_key = current_user_key();
    let container_name = resolve_container_name(&spec.app_id, &user_key);
    let session_id = uuid::Uuid::new_v4().to_string();
    let token_str = uuid::Uuid::new_v4().simple().to_string();
    let token = SecretToken::new(&token_str).expect("non-empty token");
    let shared_host = detect_shared_host(engine, &container_name);

    let plan = ContainerLaunchPlan {
        engine,
        session_id: session_id.clone(),
        container_name: container_name.clone(),
        image: image_id.to_owned(),
        version: spec.version.clone(),
        host_port,
        home_volume: format!("sciget-home-{}", spec.app_id),
        storage_host_path,
        storage_mount_name: "neurodesktop-storage".into(),
        extra_data_host_path: spec.shares.first().map(|s| expand_storage_dir(&s.host_path)),
        cvmfs_mode: spec.cvmfs,
        shared_host,
        user_key,
        host_uid: None,
        host_gid: None,
        jupyter_token: token_str,
        extra_env: spec.env.clone(),
    };

    let container_id = match start_container(&plan) {
        Ok(id) => id,
        Err(err) => {
            let msg = err.to_string();
            sink.emit(
                Event::Failed {
                    attempt,
                    error: SessionError {
                        code: "container_start_failed".into(),
                        message: msg.clone(),
                        phase: Some("booting".into()),
                        retryable: true,
                        gpu_related: false,
                    },
                },
                Some(format!("Container launch failed: {msg}")),
            );
            return;
        }
    };

    if let Ok(mut guard) = active_container.lock() {
        *guard = Some(ActiveContainer {
            engine,
            session_id: session_id.clone(),
        });
    }

    if active.load(Ordering::Acquire) != attempt.0 {
        let _ = stop_owned_container(engine, &session_id, 5);
        return;
    }

    sink.emit(
        Event::BootPhaseChanged {
            attempt,
            phase: BootPhase::StartingJupyter,
        },
        Some(format!(
            "Started container {container_name} ({container_id}); waiting for JupyterLab on 127.0.0.1:{host_port}"
        )),
    );

    match wait_for_jupyter_ready(
        host_port,
        &token,
        Duration::from_secs(90),
        Duration::from_millis(500),
    ) {
        Ok(endpoint) => {
            if active.load(Ordering::Acquire) != attempt.0 {
                let _ = stop_owned_container(engine, &session_id, 5);
                return;
            }
            let running = RunningSession {
                vm_or_container_id: container_name,
                capabilities: BackendCapabilities {
                    native_desktop: false,
                    jupyter: true,
                    focus_desktop: false,
                    gpu: false,
                    byte_progress: false,
                    diagnostics: true,
                    screenshot: false,
                },
                jupyter: Some(endpoint),
                jupyter_window: JupyterWindowState::Closed,
                desktop: DesktopSurfaceState::Unavailable,
                gpu: GpuOutcome::NotApplicable,
            };
            sink.emit(
                Event::SessionReady { attempt, running },
                Some("Container JupyterLab is ready".into()),
            );
        }
        Err(err) => {
            let _ = stop_owned_container(engine, &session_id, 5);
            if let Ok(mut guard) = active_container.lock() {
                *guard = None;
            }
            let msg = err.to_string();
            sink.emit(
                Event::Failed {
                    attempt,
                    error: SessionError {
                        code: "jupyter_timeout".into(),
                        message: msg.clone(),
                        phase: Some("starting_jupyter".into()),
                        retryable: true,
                        gpu_related: false,
                    },
                },
                Some(format!("Container JupyterLab readiness failed: {msg}")),
            );
        }
    }
}

/// Probes host availability of Built-in VM, Docker, and Podman off the UI thread.
pub fn probe_backends_async(handle: AppHandle<AppState>, vm: Arc<BuiltinVmAdapter>) {
    spawn_worker("sciget-probe-backends", move || {
        let builtin_vm = if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
            Availability::Blocked {
                code: BlockCode::UnsupportedArchitecture,
                hint: "Built-in VM requires Apple Silicon — use Docker or Podman on Intel Mac"
                    .into(),
            }
        } else {
            match vm.resolved_executable() {
                Ok(_) => Availability::Ready,
                Err(msg) => Availability::Blocked {
                    code: BlockCode::VirtualizationUnavailable,
                    hint: msg,
                },
            }
        };
        let docker = probe_container_engine(BackendKind::Docker);
        let podman = probe_container_engine(BackendKind::Podman);
        let status = BackendStatus {
            builtin_vm,
            docker,
            podman,
        };
        handle.update(move |state, _| {
            state.backends = status;
        });
    });
}

/// Refreshes `domains.json` in the background and updates `AppState` on completion.
pub fn refresh_catalog_async(
    handle: AppHandle<AppState>,
    store: CatalogStore,
    app_version: Version,
    fallback: Catalog,
) {
    spawn_worker("sciget-refresh-catalog", move || match store.refresh(&app_version, &fallback) {
        Ok(loaded) => {
            handle.update(move |state, _| {
                state.catalog = loaded.catalog;
                state.offline_banner = None;
                state.push_log("Catalog refreshed from remote apps-catalog");
            });
        }
        Err(err) => {
            let msg = format!("Offline — showing cached/bundled catalog ({err})");
            handle.update(move |state, _| {
                state.offline_banner = Some(msg.clone());
                state.push_log(msg);
            });
        }
    });
}

/// Fetches release tags for a domain's `release_history_url` off the UI thread.
pub fn fetch_release_tags_async(handle: AppHandle<AppState>, domain_id: String, url: String) {
    spawn_worker("sciget-fetch-releases", move || match fetch_release_tags(&url) {
        Ok(tags) if !tags.is_empty() => {
            handle.update(move |state, _| {
                state.available_versions.insert(domain_id, tags);
            });
        }
        Ok(_) => {}
        Err(err) => {
            log::debug!("Could not load release history for {domain_id}: {err}");
        }
    });
}

/// Fetches and cryptographically verifies a signed `rune-update` `latest.json` manifest.
pub fn check_for_updates_async(
    handle: AppHandle<AppState>,
    req_id: u64,
    previous_sequence: Option<PersistedUpdateSequence>,
) {
    spawn_worker("sciget-check-updates", move || {
        let feed_url = configured_update_feed_url();
        let pubkeys = configured_update_pubkeys();

        if pubkeys.is_empty() {
            handle.update(move |state, _| {
                if state.update_check_req_id != req_id {
                    return;
                }
                state.update_status = UpdateUiStatus::UpToDate {
                    detail: format!(
                        "v{} (signed update verification is enabled in official release builds)",
                        env!("CARGO_PKG_VERSION")
                    ),
                };
            });
            return;
        }

        let key_refs: Vec<&str> = pubkeys.iter().map(String::as_str).collect();
        let target = current_target_key();
        let prev_seq_state = previous_sequence
            .as_ref()
            .filter(|s| s.channel == UPDATE_CHANNEL)
            .map(PersistedUpdateSequence::to_sequence_state);
        match check_for_updates(
            &feed_url,
            &key_refs,
            env!("CARGO_PKG_VERSION"),
            target,
            prev_seq_state.as_ref(),
        ) {
            Ok((UpdateCheckOutcome::UpToDate { current_version }, next_seq)) => {
                let persisted = next_seq
                    .as_ref()
                    .map(|s| PersistedUpdateSequence::from_state(UPDATE_CHANNEL, s));
                handle.update(move |state, _| {
                    if state.update_check_req_id != req_id {
                        return;
                    }
                    if let Some(seq) = persisted {
                        state.save_update_sequence(seq);
                    }
                    state.update_status = UpdateUiStatus::UpToDate {
                        detail: format!("You are up to date (v{current_version})"),
                    };
                });
            }
            Ok((
                UpdateCheckOutcome::Available {
                    version,
                    release_page_url,
                    download_url,
                    sha256_hex,
                    size,
                    ..
                },
                next_seq,
            )) => {
                let persisted = next_seq
                    .as_ref()
                    .map(|s| PersistedUpdateSequence::from_state(UPDATE_CHANNEL, s));
                handle.update(move |state, _| {
                    if state.update_check_req_id != req_id {
                        return;
                    }
                    if let Some(seq) = persisted {
                        state.save_update_sequence(seq);
                    }
                    state.push_log(format!("Signed update available: v{version}"));
                    state.update_status = UpdateUiStatus::Available {
                        version,
                        url: release_page_url,
                        download_url,
                        sha256_hex,
                        size,
                    };
                });
            }
            Err(err) => {
                let msg = err.to_string();
                handle.update(move |state, _| {
                    if state.update_check_req_id != req_id {
                        return;
                    }
                    state.update_status = UpdateUiStatus::Error(msg);
                });
            }
        }
    });
}

/// Downloads a signed update archive off the UI thread, verifies its exact byte size and
/// SHA-256 digest against the Ed25519-signed manifest metadata, and reports the verified path.
pub fn download_verified_update_async(
    handle: AppHandle<AppState>,
    req_id: u64,
    version: String,
    release_page_url: String,
    download_url: String,
    sha256_hex: String,
    size: u64,
) {
    spawn_worker("sciget-download-update", move || {
        let dest_dir = default_update_download_dir();
        match download_and_verify_update(&download_url, &version, &sha256_hex, size, &dest_dir) {
            Ok(saved_path) => {
                let display_path = saved_path.display().to_string();
                handle.update(move |state, _| {
                    if state.update_check_req_id != req_id {
                        return;
                    }
                    state.push_log(format!(
                        "Verified update v{version} (SHA-256 matched) saved to {display_path}"
                    ));
                    state.update_status = UpdateUiStatus::Downloaded {
                        version,
                        path: display_path,
                        url: release_page_url,
                    };
                });
            }
            Err(err) => {
                let msg = err.to_string();
                handle.update(move |state, _| {
                    if state.update_check_req_id != req_id {
                        return;
                    }
                    state.push_log(format!("Verified update download failed: {msg}"));
                    state.update_status = UpdateUiStatus::Error(msg);
                });
            }
        }
    });
}

fn spawn_worker(name: &'static str, work: impl FnOnce() + Send + 'static) {
    if let Err(err) = thread::Builder::new().name(name.into()).spawn(work) {
        log::error!("failed to spawn worker thread '{name}': {err}");
    }
}
