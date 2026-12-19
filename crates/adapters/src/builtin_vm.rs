//! Built-in VM (`NeurodeskAppX --headless`) backend adapter.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use sciget_core::{
    ArtifactProgress, BackendCapabilities, BootPhase, CvmfsMode, GpuChoice, GpuOutcome, HomeMode,
    JupyterEndpoint, JupyterWindowState, LaunchSpec, PullProgress, RunningSession, SecretToken,
    SessionError, DesktopSurfaceState,
};
use sciget_ndappx::{
    ClientError, CreateVmRequest, CvmfsConfig, DisplayConfig, GlassRequest, HomeConfig,
    InfoResponse, JupyterRequestConfig, NdappxClient, NdappxSupervisor, NetworkConfig,
    OperationProgress, OperationState, PullRequest, ShareConfig, SpawnConfig, StorageConfig,
    SupervisorError, TcpGlassClient,
};
use url::Url;

pub const NDAPPX_BIN_ENV: &str = "SCIGET_NDAPPX_BIN";
pub const NDAPPX_CACHE_DIR_ENV: &str = "SCIGET_NDAPPX_CACHE_DIR";
pub const NDAPPX_POLL_MS_ENV: &str = "SCIGET_NDAPPX_POLL_MS";
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Clone)]
pub struct BuiltinVmConfig {
    /// Explicit path override for the `NeurodeskAppX` (or `fake-ndappx`) binary.
    /// When `None`, falls back to `SCIGET_NDAPPX_BIN`, bundled helper paths, and `PATH`.
    pub executable: Option<PathBuf>,
    /// Explicit absolute cache directory override.
    pub cache_dir: Option<PathBuf>,
    /// Polling cadence for `/v1/operations/{id}` (defaults to 500 ms).
    pub poll_interval: Duration,
    /// Extra child-only environment variables (used safely by tests without mutating process env).
    pub child_env: Vec<(String, String)>,
}

impl Default for BuiltinVmConfig {
    fn default() -> Self {
        let poll_interval = std::env::var(NDAPPX_POLL_MS_ENV)
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&ms| ms > 0)
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_POLL_INTERVAL);
        Self {
            executable: None,
            cache_dir: None,
            poll_interval,
            child_env: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct BuiltinVmDiagnostics {
    pub resolved_binary: Option<PathBuf>,
    pub supervisor_running: bool,
    pub log_file_path: Option<PathBuf>,
    pub stderr_tail: Vec<String>,
}

#[derive(Debug)]
pub enum PreflightOutcome {
    Passed {
        info: InfoResponse,
        backend: Option<String>,
    },
    Failed(SessionError),
    BackendExited(String),
}

#[derive(Debug)]
pub enum PullOutcome {
    Ready(String),
    Cancelled,
    Failed(SessionError),
    BackendExited(String),
}

#[derive(Debug)]
pub enum StartOutcome {
    Ready(RunningSession),
    Cancelled,
    Failed(SessionError),
    BackendExited(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownOutcome {
    Stopped,
    TimedOut504,
}

#[derive(Debug, Default)]
struct LiveSupervisor {
    supervisor: Option<NdappxSupervisor>,
    info: Option<InfoResponse>,
}

/// Thread-safe controller owning at most one live `NeurodeskAppX --headless` child process.
#[derive(Debug)]
pub struct BuiltinVmAdapter {
    config: BuiltinVmConfig,
    live: Mutex<LiveSupervisor>,
}

impl Default for BuiltinVmAdapter {
    fn default() -> Self {
        Self::new(BuiltinVmConfig::default())
    }
}

impl BuiltinVmAdapter {
    pub fn new(config: BuiltinVmConfig) -> Self {
        Self {
            config,
            live: Mutex::new(LiveSupervisor::default()),
        }
    }

    pub fn resolved_executable(&self) -> Result<PathBuf, String> {
        if let Some(ref explicit) = self.config.executable {
            return Ok(explicit.clone());
        }
        resolve_ndappx_executable()
    }

    pub fn cache_dir(&self) -> PathBuf {
        if let Some(ref explicit) = self.config.cache_dir {
            return explicit.clone();
        }
        default_ndappx_cache_dir()
    }

    pub fn has_active_supervisor(&self) -> bool {
        self.live
            .lock()
            .map(|g| g.supervisor.is_some())
            .unwrap_or(false)
    }

    pub fn diagnostics(&self) -> BuiltinVmDiagnostics {
        let resolved_binary = self.resolved_executable().ok();
        match self.live.lock() {
            Ok(guard) => {
                if let Some(ref sup) = guard.supervisor {
                    BuiltinVmDiagnostics {
                        resolved_binary,
                        supervisor_running: true,
                        log_file_path: sup.log_file_path(),
                        stderr_tail: sup.stderr_tail(),
                    }
                } else {
                    BuiltinVmDiagnostics {
                        resolved_binary,
                        supervisor_running: false,
                        log_file_path: None,
                        stderr_tail: Vec::new(),
                    }
                }
            }
            Err(_) => BuiltinVmDiagnostics {
                resolved_binary,
                supervisor_running: false,
                log_file_path: None,
                stderr_tail: Vec::new(),
            },
        }
    }

    /// Spawns `NeurodeskAppX --headless` (if not already running) and validates `/v1/info` + `/v1/virtualization`.
    pub fn preflight(&self) -> PreflightOutcome {
        let executable = match self.resolved_executable() {
            Ok(p) => p,
            Err(msg) => {
                return PreflightOutcome::Failed(SessionError {
                    code: "ndappx_binary_missing".into(),
                    message: msg,
                    phase: Some("preflight".into()),
                    retryable: true,
                    gpu_related: false,
                });
            }
        };

        let cache_dir = self.cache_dir();
        if let Err(e) = std::fs::create_dir_all(&cache_dir) {
            return PreflightOutcome::Failed(SessionError {
                code: "cache_dir_unavailable".into(),
                message: format!("Could not create cache directory {}: {e}", cache_dir.display()),
                phase: Some("preflight".into()),
                retryable: true,
                gpu_related: false,
            });
        }

        let client = {
            let mut guard = self.live.lock().unwrap_or_else(|p| p.into_inner());
            let needs_spawn = match guard.supervisor.as_mut() {
                None => true,
                Some(sup) => sup.try_exit_status().is_some(),
            };
            if needs_spawn {
                guard.supervisor = None;
                guard.info = None;
                let cfg = SpawnConfig {
                    executable,
                    cache_dir,
                    extra_args: Vec::new(),
                    env: self.config.child_env.clone(),
                };
                match NdappxSupervisor::spawn(&cfg) {
                    Ok(sup) => {
                        let client = sup.client_with_poll_interval(self.config.poll_interval);
                        guard.supervisor = Some(sup);
                        client
                    }
                    Err(err) => {
                        return map_spawn_error(err);
                    }
                }
            } else {
                guard
                    .supervisor
                    .as_ref()
                    .expect("supervisor present")
                    .client_with_poll_interval(self.config.poll_interval)
            }
        };

        let info = match client.info() {
            Ok(info) => {
                if let Ok(mut guard) = self.live.lock() {
                    guard.info = Some(info.clone());
                }
                info
            }
            Err(err) => return self.map_preflight_client_error(err),
        };

        match client.virtualization() {
            Ok(virt) if virt.accessible => PreflightOutcome::Passed {
                info,
                backend: virt.backend,
            },
            Ok(virt) => PreflightOutcome::Failed(SessionError {
                code: virt
                    .reason
                    .unwrap_or_else(|| "virtualization_unavailable".into()),
                message: virt
                    .message
                    .unwrap_or_else(|| "Hardware virtualization is not accessible on this host".into()),
                phase: Some("preflight".into()),
                retryable: true,
                gpu_related: false,
            }),
            Err(err) => self.map_preflight_client_error(err),
        }
    }

    pub fn pull_image(
        &self,
        spec: &LaunchSpec,
        mut on_progress: impl FnMut(PullProgress) -> bool,
    ) -> PullOutcome {
        let Some(client) = self.active_client() else {
            return PullOutcome::BackendExited(
                "NeurodeskAppX process is not running during image pull".into(),
            );
        };

        let op = match client.pull_image(&PullRequest {
            reference: spec.image.clone(),
            refresh: None,
        }) {
            Ok(op) => op,
            Err(err) => return self.map_pull_client_error(err),
        };

        let polled = client.poll_operation_until(&op.id, |update| {
            if let Some(ref prog) = update.progress {
                on_progress(map_pull_progress(prog))
            } else {
                true
            }
        });

        match polled {
            Ok(None) => PullOutcome::Cancelled,
            Ok(Some(final_op)) => match final_op.state {
                OperationState::Succeeded => {
                    let image_id = final_op
                        .result
                        .as_ref()
                        .and_then(|v| v.get("image_id"))
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned)
                        .or(final_op.resource_id)
                        .unwrap_or_else(|| spec.image.clone());
                    PullOutcome::Ready(image_id)
                }
                OperationState::Cancelled => PullOutcome::Cancelled,
                OperationState::Failed | OperationState::Queued | OperationState::Running => {
                    let err = final_op.error.map_or_else(
                        || SessionError {
                            code: "pull_failed".into(),
                            message: "Image pull failed".into(),
                            phase: Some("pulling".into()),
                            retryable: true,
                            gpu_related: false,
                        },
                        |body| SessionError {
                            code: body.code,
                            message: body.message,
                            phase: Some("pulling".into()),
                            retryable: true,
                            gpu_related: false,
                        },
                    );
                    PullOutcome::Failed(err)
                }
            },
            Err(err) => self.map_pull_client_error(err),
        }
    }

    pub fn start_session(
        &self,
        spec: &LaunchSpec,
        image_id: &str,
        mut on_phase: impl FnMut(BootPhase) -> bool,
    ) -> StartOutcome {
        let Some(client) = self.active_client() else {
            return StartOutcome::BackendExited(
                "NeurodeskAppX process is not running during VM boot".into(),
            );
        };

        let req = build_create_vm_request(spec, image_id);
        let op = match client.create_vm(&req) {
            Ok(op) => op,
            Err(err) => return self.map_start_client_error(err),
        };

        let mut last_phase: Option<String> = None;
        let polled = client.poll_operation_until(&op.id, |update| {
            if let Some(ref prog) = update.progress
                && !prog.phase.is_empty()
            {
                let phase_str = prog.phase.clone();
                if last_phase.as_deref() != Some(phase_str.as_str()) {
                    last_phase = Some(phase_str.clone());
                    return on_phase(parse_boot_phase(&phase_str));
                }
            }
            true
        });

        match polled {
            Ok(None) => StartOutcome::Cancelled,
            Ok(Some(final_op)) => match final_op.state {
                OperationState::Succeeded => {
                    let info = self.live.lock().ok().and_then(|g| g.info.clone());
                    let running = parse_running_session(spec, &final_op, info.as_ref());
                    StartOutcome::Ready(running)
                }
                OperationState::Cancelled => StartOutcome::Cancelled,
                OperationState::Failed | OperationState::Queued | OperationState::Running => {
                    let err = final_op.error.map_or_else(
                        || SessionError {
                            code: "vm_boot_failed".into(),
                            message: "Virtual machine failed to boot".into(),
                            phase: last_phase.clone(),
                            retryable: true,
                            gpu_related: last_phase.as_deref() == Some("configuring_graphics"),
                        },
                        |body| {
                            let gpu_related = body.code.starts_with("gpu_")
                                || last_phase.as_deref() == Some("configuring_graphics");
                            SessionError {
                                code: body.code,
                                message: body.message,
                                phase: last_phase.clone(),
                                retryable: true,
                                gpu_related,
                            }
                        },
                    );
                    StartOutcome::Failed(err)
                }
            },
            Err(err) => self.map_start_client_error(err),
        }
    }

    /// Returns `true` when the active `NeurodeskAppX --headless` server advertises
    /// Option 5A in-app Glass framebuffer streaming (`capabilities: ["glass_stream"]`).
    pub fn supports_glass_stream(&self) -> bool {
        self.live
            .lock()
            .ok()
            .and_then(|g| g.info.as_ref().map(|i| i.has_capability("glass_stream")))
            .unwrap_or(false)
    }

    /// Connects a full-duplex `ndappx-glass-v1` framebuffer & input stream for `vm_id`.
    pub fn open_glass_stream(&self, vm_id: &str) -> Result<TcpGlassClient, String> {
        let conn = {
            let guard = self
                .live
                .lock()
                .map_err(|_| "NeurodeskAppX state lock poisoned".to_owned())?;
            guard
                .supervisor
                .as_ref()
                .map(|s| s.connection().clone())
                .ok_or_else(|| "NeurodeskAppX process is not running".to_owned())?
        };
        TcpGlassClient::connect(&conn, vm_id).map_err(|e| e.to_string())
    }

    pub fn open_desktop(&self, vm_id: &str, focus_if_open: bool) -> Result<(), String> {
        let Some(client) = self.active_client() else {
            return Err("NeurodeskAppX process is not running".into());
        };
        let op = client
            .open_glass(
                vm_id,
                &GlassRequest {
                    focus_if_open: Some(focus_if_open),
                },
            )
            .map_err(|e| e.to_string())?;
        let final_op = client
            .poll_operation(&op.id, |_| {})
            .map_err(|e| e.to_string())?;
        match final_op.state {
            OperationState::Succeeded => Ok(()),
            _ => Err(final_op
                .error
                .map(|e| format!("[{}] {}", e.code, e.message))
                .unwrap_or_else(|| "Failed to open integrated desktop".into())),
        }
    }

    /// Requests graceful VM shutdown. On HTTP `504`, keeps the supervisor alive and returns
    /// `ShutdownOutcome::TimedOut504` so the reducer can schedule a retry with a longer timeout.
    pub fn shutdown(&self, timeout_seconds: u32) -> ShutdownOutcome {
        let Some(client) = self.active_client() else {
            return ShutdownOutcome::Stopped;
        };
        match client.shutdown(timeout_seconds) {
            Ok(_) => {
                let sup = self
                    .live
                    .lock()
                    .ok()
                    .and_then(|mut g| {
                        g.info = None;
                        g.supervisor.take()
                    });
                if let Some(s) = sup {
                    s.finish_after_shutdown();
                }
                ShutdownOutcome::Stopped
            }
            Err(ClientError::ShutdownTimeout) => ShutdownOutcome::TimedOut504,
            Err(_) => {
                let sup = self
                    .live
                    .lock()
                    .ok()
                    .and_then(|mut g| {
                        g.info = None;
                        g.supervisor.take()
                    });
                if let Some(s) = sup {
                    s.finish_after_shutdown();
                }
                ShutdownOutcome::Stopped
            }
        }
    }

    /// Best-effort synchronous cleanup when the app is exiting.
    pub fn force_drop_supervisor(&self) {
        let sup = self.live.lock().ok().and_then(|mut g| {
            g.info = None;
            g.supervisor.take()
        });
        drop(sup);
    }

    fn active_client(&self) -> Option<NdappxClient> {
        let guard = self.live.lock().ok()?;
        guard
            .supervisor
            .as_ref()
            .map(|s| s.client_with_poll_interval(self.config.poll_interval))
    }

    fn check_exited_diagnostic(&self, fallback: String) -> Option<String> {
        let mut guard = self.live.lock().ok()?;
        let exited = guard
            .supervisor
            .as_mut()
            .and_then(|s| s.try_exit_status());
        if let Some(status) = exited {
            let tail = guard
                .supervisor
                .as_ref()
                .map(|s| s.stderr_tail().join("\n"))
                .unwrap_or_default();
            guard.supervisor = None;
            guard.info = None;
            let detail = if tail.is_empty() {
                format!("NeurodeskAppX exited unexpectedly ({status}): {fallback}")
            } else {
                format!("NeurodeskAppX exited unexpectedly ({status}): {tail}")
            };
            return Some(detail);
        }
        None
    }

    fn map_preflight_client_error(&self, err: ClientError) -> PreflightOutcome {
        if let Some(diag) = self.check_exited_diagnostic(err.to_string()) {
            return PreflightOutcome::BackendExited(diag);
        }
        PreflightOutcome::Failed(client_error_to_session_error(err, "preflight"))
    }

    fn map_pull_client_error(&self, err: ClientError) -> PullOutcome {
        if let Some(diag) = self.check_exited_diagnostic(err.to_string()) {
            return PullOutcome::BackendExited(diag);
        }
        PullOutcome::Failed(client_error_to_session_error(err, "pulling"))
    }

    fn map_start_client_error(&self, err: ClientError) -> StartOutcome {
        if let Some(diag) = self.check_exited_diagnostic(err.to_string()) {
            return StartOutcome::BackendExited(diag);
        }
        StartOutcome::Failed(client_error_to_session_error(err, "booting"))
    }
}

/// Resolves the `NeurodeskAppX` executable path:
/// 1. `SCIGET_NDAPPX_BIN` environment override (used by T4 tests and local dev)
/// 2. Bundled helper locations adjacent to `current_exe()`
/// 3. `PATH` lookup for `NeurodeskAppX` / `NeurodeskAppX.exe`
pub fn resolve_ndappx_executable() -> Result<PathBuf, String> {
    if let Ok(raw) = std::env::var(NDAPPX_BIN_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }

    let bin_name = if cfg!(target_os = "windows") {
        "NeurodeskAppX.exe"
    } else {
        "NeurodeskAppX"
    };

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let candidates = [
            dir.join(bin_name),
            dir.join("../Helpers").join(bin_name),
            dir.join("../libexec/sciget").join(bin_name),
            dir.join("../libexec").join(bin_name),
        ];
        for cand in candidates {
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(bin_name);
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }

    Err(format!(
        "Could not locate {bin_name}. Set {NDAPPX_BIN_ENV} or install a bundled Sciget release."
    ))
}

/// Returns an absolute cache directory for `NeurodeskAppX --headless`.
pub fn default_ndappx_cache_dir() -> PathBuf {
    if let Ok(raw) = std::env::var(NDAPPX_CACHE_DIR_ENV) {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute() {
            return p;
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Caches/org.sciget.desktop/ndappx");
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("sciget-app-v2").join("ndappx");
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return p.join("sciget-app-v2/ndappx");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".cache/sciget-app-v2/ndappx");
        }
    }
    std::env::temp_dir().join("sciget-app-v2-ndappx-cache")
}

/// Expands a leading `~/` to the user's home directory.
pub fn expand_storage_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).join(rest).to_string_lossy().into_owned();
    }
    if trimmed == "~"
        && let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))
    {
        return PathBuf::from(home).to_string_lossy().into_owned();
    }
    trimmed.to_owned()
}

fn map_spawn_error(err: SupervisorError) -> PreflightOutcome {
    match err {
        SupervisorError::Readiness(ready_err) => PreflightOutcome::BackendExited(format!(
            "NeurodeskAppX exited before becoming ready: {ready_err}"
        )),
        other => PreflightOutcome::Failed(SessionError {
            code: "ndappx_spawn_failed".into(),
            message: other.to_string(),
            phase: Some("preflight".into()),
            retryable: true,
            gpu_related: false,
        }),
    }
}

fn client_error_to_session_error(err: ClientError, phase: &str) -> SessionError {
    match err {
        ClientError::Api { code, message, .. } => SessionError {
            gpu_related: code.starts_with("gpu_"),
            code,
            message,
            phase: Some(phase.into()),
            retryable: true,
        },
        other => SessionError {
            code: "ndappx_client_error".into(),
            message: other.to_string(),
            phase: Some(phase.into()),
            retryable: true,
            gpu_related: false,
        },
    }
}

fn map_pull_progress(p: &OperationProgress) -> PullProgress {
    PullProgress {
        phase: if p.phase.is_empty() {
            "downloading".into()
        } else {
            p.phase.clone()
        },
        completed_bytes: p.completed_bytes,
        total_bytes: p.total_bytes,
        rate_bytes_per_sec: p.rate_bytes_per_sec,
        eta_seconds: p.eta_seconds,
        stalled: false,
        artifacts: p
            .artifacts
            .iter()
            .map(|a| ArtifactProgress {
                label: a.label.clone(),
                state: a.state.clone(),
                completed_bytes: a.completed_bytes,
                total_bytes: a.total_bytes,
            })
            .collect(),
    }
}

fn parse_boot_phase(phase: &str) -> BootPhase {
    match phase {
        "starting_vm" => BootPhase::StartingVm,
        "connecting_cvmfs" => BootPhase::ConnectingCvmfs,
        "configuring_graphics" => BootPhase::ConfiguringGraphics,
        "starting_jupyter" => BootPhase::StartingJupyter,
        "waiting_for_readiness" => BootPhase::WaitingForReadiness,
        other => BootPhase::Other(other.to_owned()),
    }
}

fn build_create_vm_request(spec: &LaunchSpec, image_id: &str) -> CreateVmRequest {
    let gpu_acceleration = match spec.resources.gpu {
        GpuChoice::Auto => None,
        GpuChoice::On => Some(true),
        GpuChoice::Off => Some(false),
    };
    let home = match spec.home {
        HomeMode::Persistent => HomeConfig {
            mode: "persistent".into(),
            id: Some(format!("sciget-{}", spec.app_id)),
        },
        HomeMode::Ephemeral => HomeConfig {
            mode: "ephemeral".into(),
            id: None,
        },
    };
    let cvmfs = match spec.cvmfs {
        CvmfsMode::Stream => CvmfsConfig {
            enabled: true,
            mirror: None,
            cache_limit_bytes: Some(spec.cvmfs_cache_limit_bytes),
        },
        CvmfsMode::Download => CvmfsConfig {
            enabled: true,
            mirror: None,
            cache_limit_bytes: None,
        },
    };
    CreateVmRequest {
        image_id: image_id.to_owned(),
        name: format!("sciget-{}", spec.app_id),
        memory_mib: spec.resources.memory_mib,
        cpus: spec.resources.cpus,
        user: "jovyan".into(),
        home,
        storage: StorageConfig {
            host_path: expand_storage_dir(&spec.storage_dir),
            create: true,
        },
        shares: spec
            .shares
            .iter()
            .map(|s| ShareConfig {
                host_path: expand_storage_dir(&s.host_path),
                guest_path: s.guest_path.clone(),
                read_only: s.read_only,
            })
            .collect(),
        network: NetworkConfig {
            enabled: true,
            allow_internet: true,
        },
        display: DisplayConfig {
            width: spec.resources.display_width,
            height: spec.resources.display_height,
            gpu_acceleration,
        },
        cvmfs,
        jupyter: Some(JupyterRequestConfig { host_port: 0 }),
        boot_timeout_seconds: 180,
        env: spec.env.clone(),
    }
}

fn parse_running_session(
    spec: &LaunchSpec,
    final_op: &sciget_ndappx::OperationResponse,
    info: Option<&InfoResponse>,
) -> RunningSession {
    let result = final_op.result.as_ref();
    let vm_id = result
        .and_then(|v| v.get("vm_id"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or_else(|| final_op.resource_id.clone())
        .unwrap_or_else(|| "vm_1".into());

    let jupyter = result
        .and_then(|v| v.get("jupyter"))
        .and_then(parse_jupyter_endpoint);

    let capabilities = BackendCapabilities {
        native_desktop: info.is_none_or(|i| i.has_capability("glass")),
        jupyter: info.is_none_or(|i| i.has_capability("jupyter")),
        focus_desktop: info.is_none_or(|i| {
            i.has_capability("glass_focus") || i.has_capability("glass_stream")
        }),
        gpu: info.is_none_or(|i| i.has_capability("gpu_auto")),
        byte_progress: true,
        diagnostics: true,
        screenshot: true,
    };

    let gpu = parse_gpu_outcome(spec, result);

    RunningSession {
        vm_or_container_id: vm_id,
        capabilities,
        jupyter,
        jupyter_window: JupyterWindowState::Closed,
        desktop: if capabilities.native_desktop {
            DesktopSurfaceState::Closed
        } else {
            DesktopSurfaceState::Unavailable
        },
        gpu,
    }
}

fn parse_jupyter_endpoint(jup: &serde_json::Value) -> Option<JupyterEndpoint> {
    let raw_url = jup.get("url")?.as_str()?;
    let raw_token = jup.get("token").and_then(|v| v.as_str()).unwrap_or("");
    let auth_url = SecretToken::new(raw_url).ok()?;
    let token = SecretToken::new(if raw_token.is_empty() { "session" } else { raw_token }).ok()?;
    let base_url = strip_query_and_fragment(raw_url).unwrap_or_else(|| raw_url.to_owned());
    Some(JupyterEndpoint {
        base_url,
        auth_url,
        token,
    })
}

fn strip_query_and_fragment(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw).ok()?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    Some(parsed.into())
}

fn parse_gpu_outcome(spec: &LaunchSpec, result: Option<&serde_json::Value>) -> GpuOutcome {
    if spec.resources.gpu == GpuChoice::Off {
        return GpuOutcome::SoftwareRequested;
    }
    if let Some(gpu_obj) = result.and_then(|r| r.get("gpu")) {
        let mode = gpu_obj.get("mode").and_then(|v| v.as_str()).unwrap_or("");
        match mode {
            "hardware" => {
                let renderer = gpu_obj
                    .get("renderer")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                return GpuOutcome::HardwareAccelerated { renderer };
            }
            "software_fallback" => {
                let reason = gpu_obj
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Host GPU unavailable")
                    .to_owned();
                return GpuOutcome::SoftwareFallback { reason };
            }
            "software" => return GpuOutcome::SoftwareRequested,
            _ => {}
        }
    }
    GpuOutcome::HardwareAccelerated { renderer: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_query_and_fragment_never_leaks_tokens() {
        let cleaned = strip_query_and_fragment("http://127.0.0.1:18888/lab?token=topsecret#foo")
            .unwrap();
        assert_eq!(cleaned, "http://127.0.0.1:18888/lab");
        assert!(!cleaned.contains("topsecret"));
    }

    #[test]
    fn default_cache_dir_is_always_absolute() {
        let dir = default_ndappx_cache_dir();
        assert!(dir.is_absolute(), "cache dir must be absolute: {dir:?}");
    }
}
