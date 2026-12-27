//! Built-in VM (`NeurodeskAppX --headless`) backend adapter aligned with OpenAPI v1.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use sciget_core::{
    ArtifactProgress, BackendCapabilities, BootPhase, CvmfsMode, DesktopSurfaceState, GpuChoice,
    GpuOutcome, HomeMode, JupyterEndpoint, JupyterWindowState, LaunchSpec, PullProgress,
    RunningSession, SecretToken, SessionError,
};
use sciget_ndappx::{
    ClientError, CreateVmRequest, CvmfsConfig, DEFAULT_READY_TIMEOUT, DisplayConfig, GlassRequest,
    HomeConfig, InfoResponse, JupyterRequestConfig, NdappxClient, NdappxSupervisor, NetworkConfig,
    OperationProgress, OperationState, PullRequest, ShareConfig, SpawnConfig, StorageConfig,
    SupervisorError, TcpGlassClient, VmJupyterResult, VmResult,
};
use url::Url;

pub const NDAPPX_BIN_ENV: &str = "SCIGET_NDAPPX_BIN";
pub const NDAPPX_CACHE_DIR_ENV: &str = "SCIGET_NDAPPX_CACHE_DIR";
pub const NDAPPX_POLL_MS_ENV: &str = "SCIGET_NDAPPX_POLL_MS";
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(500);
pub const DEFAULT_BOOT_TIMEOUT_SECONDS: u32 = 600;
/// Largest total time the API accepts. Its default of 1800 s stops large images on slow
/// connections, so `pull_stall_limit` ends a dead download instead.
pub const PULL_TIMEOUT_SECONDS: u32 = 86_400;
pub const DEFAULT_PULL_STALL_LIMIT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone)]
pub struct BuiltinVmConfig {
    /// Explicit path override for the `NeurodeskAppX` (or `fake-ndappx`) binary.
    /// When `None`, falls back to `SCIGET_NDAPPX_BIN`, bundled helper paths, and `PATH`.
    pub executable: Option<PathBuf>,
    /// Explicit absolute data/cache directory override.
    pub cache_dir: Option<PathBuf>,
    /// Polling cadence for `/v1/operations/{operation_id}` (defaults to 500 ms).
    pub poll_interval: Duration,
    /// Deadline waiting for the stdout JSON readiness line (defaults to 30 s).
    pub ready_timeout: Duration,
    /// How long an image download may receive nothing before it fails (defaults to 10 min).
    pub pull_stall_limit: Duration,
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
            ready_timeout: DEFAULT_READY_TIMEOUT,
            pull_stall_limit: DEFAULT_PULL_STALL_LIMIT,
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
        backend: String,
    },
    Cancelled,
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
    last_log_file_path: Option<PathBuf>,
    last_stderr_tail: Vec<String>,
}

struct TeardownGuard<'a>(&'a AtomicUsize);

impl Drop for TeardownGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Thread-safe controller owning at most one live `NeurodeskAppX --headless` child process.
#[derive(Debug)]
pub struct BuiltinVmAdapter {
    config: BuiltinVmConfig,
    live: Mutex<LiveSupervisor>,
    active_teardowns: AtomicUsize,
    cached_binary: OnceLock<Result<PathBuf, String>>,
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
            active_teardowns: AtomicUsize::new(0),
            cached_binary: OnceLock::new(),
        }
    }

    pub fn resolved_executable(&self) -> Result<PathBuf, String> {
        self.cached_binary
            .get_or_init(|| {
                if let Some(ref explicit) = self.config.executable {
                    return Ok(explicit.clone());
                }
                resolve_ndappx_executable()
            })
            .clone()
    }

    pub fn cache_dir(&self) -> PathBuf {
        if let Some(ref explicit) = self.config.cache_dir {
            return explicit.clone();
        }
        default_ndappx_cache_dir()
    }

    /// Non-blocking check safe to call on the UI thread (uses `try_lock`).
    /// Returns `true` both while a supervisor is live AND while an out-of-lock teardown is
    /// waiting for the OS child process to exit (preventing Windows install-dir lock races).
    pub fn has_active_supervisor(&self) -> bool {
        if self.active_teardowns.load(Ordering::Acquire) > 0 {
            return true;
        }
        self.live
            .try_lock()
            .map(|g| g.supervisor.is_some())
            .unwrap_or(true)
    }

    /// Non-blocking diagnostics snapshot safe to call on the UI thread (uses `try_lock` and
    /// cached binary resolution so UI redraws can never freeze on sidecar spawn).
    pub fn diagnostics(&self) -> BuiltinVmDiagnostics {
        let resolved_binary = self.resolved_executable().ok();
        match self.live.try_lock() {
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
                        log_file_path: guard.last_log_file_path.clone(),
                        stderr_tail: guard.last_stderr_tail.clone(),
                    }
                }
            }
            Err(_) => BuiltinVmDiagnostics {
                resolved_binary,
                supervisor_running: true,
                log_file_path: None,
                stderr_tail: Vec::new(),
            },
        }
    }

    /// Checks whether the live sidecar child has exited unexpectedly while running.
    pub fn check_child_exited(&self) -> Option<String> {
        self.check_exited_diagnostic("child process exited".into())
    }

    /// Spawns `NeurodeskAppX --headless` outside the mutex (so UI/diagnostics never stall),
    /// then validates `/v1/info` + `/v1/virtualization`.
    pub fn preflight(&self, is_cancelled: impl Fn() -> bool) -> PreflightOutcome {
        if is_cancelled() {
            return PreflightOutcome::Cancelled;
        }
        // If an idle failed supervisor is finishing its bounded teardown in the background,
        // wait briefly for it to exit so a quick Retry never runs two NeurodeskAppX instances
        // concurrently.
        let teardown_deadline = std::time::Instant::now() + Duration::from_secs(3);
        while self.active_teardowns.load(Ordering::Acquire) > 0
            && std::time::Instant::now() < teardown_deadline
        {
            if is_cancelled() {
                return PreflightOutcome::Cancelled;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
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
                message: format!(
                    "Could not create data directory {}: {e}",
                    cache_dir.display()
                ),
                phase: Some("preflight".into()),
                retryable: true,
                gpu_related: false,
            });
        }

        // Check quickly under the lock if a live supervisor already exists.
        let existing_client = {
            let mut guard = self.live.lock().unwrap_or_else(|p| p.into_inner());
            let alive = match guard.supervisor.as_mut() {
                Some(sup) => {
                    if sup.try_exit_status().is_none() {
                        true
                    } else {
                        guard.supervisor = None;
                        guard.info = None;
                        false
                    }
                }
                None => false,
            };
            if alive {
                guard
                    .supervisor
                    .as_ref()
                    .map(|s| s.client_with_poll_interval(self.config.poll_interval))
            } else {
                None
            }
        };

        let client = if let Some(c) = existing_client {
            c
        } else {
            // Spawn OUTSIDE the mutex so UI reads and cancellation never block on readiness.
            let cfg = SpawnConfig {
                executable,
                cache_dir,
                extra_args: Vec::new(),
                env: self.config.child_env.clone(),
                ready_timeout: Some(self.config.ready_timeout),
            };
            let sup = match NdappxSupervisor::spawn(&cfg) {
                Ok(sup) => sup,
                Err(err) => {
                    if is_cancelled() {
                        return PreflightOutcome::Cancelled;
                    }
                    return map_spawn_error(err);
                }
            };

            // If cancelled while spawning, tear down the newly spawned child immediately
            // so we never leak an orphan process.
            if is_cancelled() {
                let _ = sup.shutdown_gracefully(5);
                return PreflightOutcome::Cancelled;
            }

            let client = sup.client_with_poll_interval(self.config.poll_interval);
            let displaced = {
                let mut guard = self.live.lock().unwrap_or_else(|p| p.into_inner());
                guard.info = None;
                guard.supervisor.replace(sup)
            };
            if let Some(old) = displaced {
                old.finish_after_shutdown();
            }
            client
        };

        if is_cancelled() {
            return PreflightOutcome::Cancelled;
        }

        let info = match client.info() {
            Ok(info) => {
                if let Ok(mut guard) = self.live.lock() {
                    guard.info = Some(info.clone());
                }
                info
            }
            Err(err) => {
                if is_cancelled() {
                    return PreflightOutcome::Cancelled;
                }
                return self.map_preflight_client_error(err);
            }
        };

        if is_cancelled() {
            return PreflightOutcome::Cancelled;
        }

        match client.virtualization() {
            Ok(virt) if virt.accessible => PreflightOutcome::Passed {
                info,
                backend: virt.backend,
            },
            Ok(virt) => {
                let (code, message) = match virt.reason {
                    Some(r) => (r.code, r.message),
                    None => (
                        "virtualization_unavailable".into(),
                        "Hardware virtualization is not accessible on this host".into(),
                    ),
                };
                PreflightOutcome::Failed(SessionError {
                    code,
                    message,
                    phase: Some("preflight".into()),
                    retryable: true,
                    gpu_related: false,
                })
            }
            Err(err) => {
                if is_cancelled() {
                    return PreflightOutcome::Cancelled;
                }
                self.map_preflight_client_error(err)
            }
        }
    }

    pub fn pull_image(
        &self,
        spec: &LaunchSpec,
        is_cancelled: impl Fn() -> bool,
        mut on_progress: impl FnMut(PullProgress),
    ) -> PullOutcome {
        if is_cancelled() {
            return PullOutcome::Cancelled;
        }
        let Some(client) = self.active_client() else {
            return PullOutcome::BackendExited(
                "NeurodeskAppX process is not running during image pull".into(),
            );
        };

        let acc = match client.pull_image(&PullRequest {
            reference: spec.image.clone(),
            policy: None,
            platform: None,
            timeout_seconds: Some(PULL_TIMEOUT_SECONDS),
        }) {
            Ok(acc) => acc,
            Err(err) => {
                if is_cancelled() {
                    return PullOutcome::Cancelled;
                }
                return self.map_pull_client_error(err);
            }
        };

        let mut stall = StallClock::default();
        let mut stalled = false;
        let polled = client.poll_operation_until(&acc.operation_id, |update| {
            if is_cancelled() {
                return false;
            }
            if let Some(ref prog) = update.progress {
                let receiving = update.phase == "downloading"
                    && prog.total_bytes.is_none_or(|t| prog.completed_bytes < t);
                if stall.idle_time(receiving, prog.completed_bytes) >= self.config.pull_stall_limit
                {
                    stalled = !update.state.is_terminal();
                    return !stalled;
                }
                on_progress(map_pull_progress(&update.phase, prog));
            }
            !is_cancelled()
        });

        if is_cancelled() {
            return PullOutcome::Cancelled;
        }

        if stalled {
            // The API cannot cancel one pull, so end the process that runs it.
            self.force_drop_supervisor();
            return PullOutcome::Failed(SessionError {
                code: "pull_stalled".into(),
                message: format!(
                    "No data was received for {} minutes. Check your internet connection and try again.",
                    self.config.pull_stall_limit.as_secs() / 60
                ),
                phase: Some("pulling".into()),
                retryable: true,
                gpu_related: false,
            });
        }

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
                            phase: Some(final_op.phase.clone()),
                            retryable: true,
                            gpu_related: false,
                        },
                        |body| SessionError {
                            code: body.code,
                            message: body.message,
                            phase: Some(final_op.phase.clone()),
                            retryable: body.retryable,
                            gpu_related: false,
                        },
                    );
                    PullOutcome::Failed(err)
                }
            },
            Err(err) => {
                if is_cancelled() {
                    return PullOutcome::Cancelled;
                }
                self.map_pull_client_error(err)
            }
        }
    }

    pub fn start_session(
        &self,
        spec: &LaunchSpec,
        image_id: &str,
        is_cancelled: impl Fn() -> bool,
        mut on_phase: impl FnMut(BootPhase),
    ) -> StartOutcome {
        if is_cancelled() {
            return StartOutcome::Cancelled;
        }
        let Some(client) = self.active_client() else {
            return StartOutcome::BackendExited(
                "NeurodeskAppX process is not running during VM boot".into(),
            );
        };

        let req = match build_create_vm_request(spec, image_id) {
            Ok(req) => req,
            Err(err) => return StartOutcome::Failed(err),
        };
        let acc = match client.create_vm(&req) {
            Ok(acc) => acc,
            Err(err) => {
                if is_cancelled() {
                    return StartOutcome::Cancelled;
                }
                return self.map_start_client_error(err);
            }
        };

        let mut last_phase: Option<String> = None;
        let polled = client.poll_operation_until(&acc.operation_id, |update| {
            if is_cancelled() {
                return false;
            }
            if !update.phase.is_empty() && last_phase.as_deref() != Some(update.phase.as_str()) {
                last_phase = Some(update.phase.clone());
                on_phase(parse_boot_phase(&update.phase));
            }
            !is_cancelled()
        });

        if is_cancelled() {
            return StartOutcome::Cancelled;
        }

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
                                retryable: body.retryable,
                                gpu_related,
                            }
                        },
                    );
                    StartOutcome::Failed(err)
                }
            },
            Err(err) => {
                if is_cancelled() {
                    return StartOutcome::Cancelled;
                }
                self.map_start_client_error(err)
            }
        }
    }

    /// Returns `true` when the active `NeurodeskAppX --headless` server advertises
    /// Option 5A in-app Glass framebuffer streaming (`capabilities.glass_stream == true`).
    pub fn supports_glass_stream(&self) -> bool {
        self.live
            .try_lock()
            .ok()
            .and_then(|g| g.info.as_ref().map(|i| i.capabilities.glass_stream))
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
        let acc = client
            .open_glass(
                vm_id,
                &GlassRequest {
                    focus_if_open: Some(focus_if_open),
                    ..Default::default()
                },
            )
            .map_err(|e| e.to_string())?;
        let final_op = client
            .poll_operation(&acc.operation_id, |_| {})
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
                let sup = self.live.lock().ok().and_then(|mut g| {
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
                let sup = self.live.lock().ok().and_then(|mut g| {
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

    /// Best-effort synchronous cleanup when the app is exiting or retiring an idle failed sidecar.
    pub fn force_drop_supervisor(&self) {
        let sup = {
            let Ok(mut g) = self.live.lock() else {
                return;
            };
            g.info = None;
            if let Some(s) = g.supervisor.take() {
                g.last_log_file_path = s.log_file_path();
                g.last_stderr_tail = s.stderr_tail();
                // Increment while holding `self.live` so `has_active_supervisor()` has no gap
                // between removing `g.supervisor` and the child process actually exiting.
                self.active_teardowns.fetch_add(1, Ordering::AcqRel);
                Some(s)
            } else {
                None
            }
        };
        if let Some(s) = sup {
            let _guard = TeardownGuard(&self.active_teardowns);
            s.finish_after_shutdown_bounded(Duration::from_secs(2));
        }
    }

    fn active_client(&self) -> Option<NdappxClient> {
        let guard = self.live.lock().ok()?;
        guard
            .supervisor
            .as_ref()
            .map(|s| s.client_with_poll_interval(self.config.poll_interval))
    }

    fn check_exited_diagnostic(&self, fallback: String) -> Option<String> {
        let mut guard = self.live.try_lock().ok()?;
        let exited = guard.supervisor.as_mut().and_then(|s| s.try_exit_status());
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
/// 1. `SCIGET_NDAPPX_BIN` environment override (T4 tests & local dev)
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
            dir.join("../share/sciget").join(bin_name),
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

/// Returns a durable, OS-appropriate absolute data directory for `NeurodeskAppX --cache-dir`
/// (avoiding volatile `~/Library/Caches` / `~/.cache` so persistent VM homes are not purged).
pub fn default_ndappx_cache_dir() -> PathBuf {
    if let Ok(raw) = std::env::var(NDAPPX_CACHE_DIR_ENV) {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute() {
            return p;
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Application Support/org.sciget.desktop/ndappx");
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local)
            .join("org.sciget.desktop")
            .join("ndappx");
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return p.join("sciget-app-v2/ndappx");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".local/share/sciget-app-v2/ndappx");
        }
    }
    std::env::temp_dir().join("sciget-app-v2-ndappx-data")
}

/// Expands a leading `~/` or `~\` to the user's home directory.
pub fn expand_storage_dir(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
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

/// Picks an available loopback TCP port in `1024..=65535` as required by `VMRequest.jupyter.host_port`.
pub fn allocate_loopback_jupyter_port() -> Result<u16, SessionError> {
    for _ in 0..8 {
        if let Ok(listener) = TcpListener::bind("127.0.0.1:0")
            && let Ok(addr) = listener.local_addr()
            && addr.port() >= 1024
        {
            return Ok(addr.port());
        }
    }
    Err(SessionError {
        code: "jupyter_port_allocation_failed".into(),
        message: "Could not allocate a free local TCP port (>= 1024) for JupyterLab".into(),
        phase: Some("booting".into()),
        retryable: true,
        gpu_related: false,
    })
}

/// Validates guest environment variable names against `headless.openapi.json` (`Environment` schema):
/// must match `^[A-Za-z_][A-Za-z0-9_]*$`, must not start with `CCX3_` or `VMSH_`, and values
/// must not contain NUL bytes.
pub fn validate_guest_env(
    env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, SessionError> {
    let mut validated = BTreeMap::new();
    for (k, v) in env {
        let mut chars = k.chars();
        let valid_start = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
        let valid_rest = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid_start || !valid_rest || k.starts_with("CCX3_") || k.starts_with("VMSH_") {
            return Err(SessionError {
                code: "invalid_env_name".into(),
                message: format!(
                    "Invalid guest environment variable name '{k}' (reserved CCX3_/VMSH_ prefix or illegal characters)"
                ),
                phase: Some("booting".into()),
                retryable: false,
                gpu_related: false,
            });
        }
        if v.contains('\0') {
            return Err(SessionError {
                code: "invalid_env_value".into(),
                message: format!("Guest environment variable '{k}' contains a NUL byte"),
                phase: Some("booting".into()),
                retryable: false,
                gpu_related: false,
            });
        }
        validated.insert(k.clone(), v.clone());
    }
    Ok(validated)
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
        ClientError::Api {
            code,
            message,
            retryable,
            ..
        } => SessionError {
            gpu_related: code.starts_with("gpu_"),
            code,
            message,
            phase: Some(phase.into()),
            retryable,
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

/// Measures how long a download has received nothing.
#[derive(Debug, Default)]
struct StallClock {
    last_poll: Option<Instant>,
    completed_bytes: u64,
    idle: Duration,
}

impl StallClock {
    /// A longer gap between polls means that the computer slept.
    const MAX_POLL_GAP: Duration = Duration::from_secs(30);

    fn idle_time(&mut self, receiving: bool, completed_bytes: u64) -> Duration {
        let now = Instant::now();
        let gap = self.last_poll.map_or(Duration::ZERO, |t| now - t);
        if !receiving || completed_bytes != self.completed_bytes {
            self.idle = Duration::ZERO;
        } else if gap <= Self::MAX_POLL_GAP {
            self.idle += gap;
        }
        self.last_poll = Some(now);
        self.completed_bytes = completed_bytes;
        self.idle
    }
}

fn map_pull_progress(phase: &str, p: &OperationProgress) -> PullProgress {
    PullProgress {
        phase: if phase.is_empty() {
            "downloading".into()
        } else {
            phase.to_owned()
        },
        completed_bytes: p.completed_bytes,
        total_bytes: p.total_bytes,
        rate_bytes_per_sec: p
            .rate_bytes_per_second
            .filter(|r| r.is_finite() && *r >= 0.0)
            .map(|r| r.round() as u64),
        eta_seconds: p
            .eta_seconds
            .filter(|e| e.is_finite() && *e >= 0.0)
            .map(|e| e.ceil() as u64),
        stalled: false,
        artifacts: p
            .artifacts
            .iter()
            .map(|a| ArtifactProgress {
                label: a.name.clone(),
                state: a.state.clone(),
                completed_bytes: a.completed_bytes,
                total_bytes: a.total_bytes,
            })
            .collect(),
    }
}

fn parse_boot_phase(phase: &str) -> BootPhase {
    match phase {
        "queued" | "checking" | "booting" | "starting_vm" => BootPhase::StartingVm,
        "connecting_cvmfs" => BootPhase::ConnectingCvmfs,
        "configuring_graphics" => BootPhase::ConfiguringGraphics,
        "desktop_starting" | "starting_jupyter" => BootPhase::StartingJupyter,
        "window_opening" | "waiting_for_readiness" | "complete" => BootPhase::WaitingForReadiness,
        other => BootPhase::Other(other.to_owned()),
    }
}

fn build_create_vm_request(
    spec: &LaunchSpec,
    image_id: &str,
) -> Result<CreateVmRequest, SessionError> {
    let storage_path = expand_storage_dir(&spec.storage_dir);
    if !Path::new(&storage_path).is_absolute() {
        return Err(SessionError {
            code: "invalid_storage_path".into(),
            message: format!(
                "Storage directory must be an absolute path, got '{}'",
                spec.storage_dir
            ),
            phase: Some("booting".into()),
            retryable: false,
            gpu_related: false,
        });
    }

    let env = validate_guest_env(&spec.env)?;
    let host_port = allocate_loopback_jupyter_port()?;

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
            cache_limit_bytes: Some(spec.cvmfs_cache_limit_bytes.max(1)),
        },
        CvmfsMode::Download => CvmfsConfig {
            enabled: true,
            mirror: None,
            cache_limit_bytes: None,
        },
    };
    Ok(CreateVmRequest {
        image_id: image_id.to_owned(),
        name: format!("sciget-{}", spec.app_id),
        memory_mib: spec.resources.memory_mib,
        cpus: spec.resources.cpus,
        user: "jovyan".into(),
        home,
        storage: StorageConfig {
            host_path: storage_path,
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
            width: spec.resources.display_width.clamp(320, 8192),
            height: spec.resources.display_height.clamp(320, 8192),
            gpu_acceleration,
        },
        cvmfs,
        jupyter: Some(JupyterRequestConfig { host_port }),
        boot_timeout_seconds: DEFAULT_BOOT_TIMEOUT_SECONDS,
        env,
    })
}

fn parse_running_session(
    spec: &LaunchSpec,
    final_op: &sciget_ndappx::OperationResponse,
    info: Option<&InfoResponse>,
) -> RunningSession {
    let parsed_result: Option<VmResult> = final_op
        .result
        .as_ref()
        .and_then(|v| serde_json::from_value(v.clone()).ok());

    let vm_id = parsed_result
        .as_ref()
        .map(|r| r.vm_id.clone())
        .or_else(|| final_op.resource_id.clone())
        .unwrap_or_else(|| "vm_1".into());

    let jupyter = parsed_result
        .as_ref()
        .and_then(|r| r.jupyter.as_ref())
        .and_then(parse_jupyter_endpoint);

    let capabilities = BackendCapabilities {
        native_desktop: info.is_none_or(|i| i.capabilities.native_glass),
        jupyter: info.is_none_or(|i| i.capabilities.jupyter_first) || jupyter.is_some(),
        focus_desktop: info.is_some_and(|i| i.capabilities.glass_focus),
        gpu: info.is_none_or(|i| i.capabilities.gpu_acceleration),
        byte_progress: true,
        diagnostics: true,
        screenshot: true,
    };

    let gpu = parse_gpu_outcome(spec, parsed_result.as_ref(), info);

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

/// Builds a `JupyterEndpoint` from OpenAPI `VMResult.jupyter { url, token }`, ensuring `auth_url`
/// carries `?token=<token>` when `url` does not already include it, while `base_url` is stripped.
fn parse_jupyter_endpoint(jup: &VmJupyterResult) -> Option<JupyterEndpoint> {
    let mut parsed = Url::parse(&jup.url).ok()?;
    let base_url = strip_query_and_fragment(&jup.url)?;

    let has_token = parsed
        .query_pairs()
        .any(|(k, v)| k.eq_ignore_ascii_case("token") && !v.is_empty());
    if !has_token && !jup.token.is_empty() {
        parsed.query_pairs_mut().append_pair("token", &jup.token);
    }

    let auth_url = SecretToken::new(parsed.as_str()).ok()?;
    let token = SecretToken::new(if jup.token.is_empty() {
        "session"
    } else {
        &jup.token
    })
    .ok()?;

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

fn parse_gpu_outcome(
    spec: &LaunchSpec,
    result: Option<&VmResult>,
    info: Option<&InfoResponse>,
) -> GpuOutcome {
    if spec.resources.gpu == GpuChoice::Off {
        return GpuOutcome::SoftwareRequested;
    }
    if let Some(fallback) = result.and_then(|r| r.gpu_fallback.as_ref()) {
        return GpuOutcome::SoftwareFallback {
            reason: fallback.message.clone(),
        };
    }
    if info.is_some_and(|i| !i.capabilities.gpu_acceleration) {
        return GpuOutcome::SoftwareRequested;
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
    fn parse_jupyter_endpoint_appends_missing_token_to_auth_url_only() {
        let jup = VmJupyterResult {
            url: "http://127.0.0.1:18888/lab".into(),
            token: "abc123".into(),
        };
        let ep = parse_jupyter_endpoint(&jup).unwrap();
        assert_eq!(ep.base_url, "http://127.0.0.1:18888/lab");
        assert_eq!(ep.auth_url.expose(), "http://127.0.0.1:18888/lab?token=abc123");
    }

    #[test]
    fn default_cache_dir_is_always_absolute() {
        let dir = default_ndappx_cache_dir();
        assert!(dir.is_absolute(), "data dir must be absolute: {dir:?}");
    }

    #[test]
    fn validate_guest_env_rejects_reserved_prefixes_and_bad_names() {
        let mut bad = BTreeMap::new();
        bad.insert("CCX3_INTERNAL".into(), "1".into());
        assert!(validate_guest_env(&bad).is_err());

        let mut bad2 = BTreeMap::new();
        bad2.insert("1BAD".into(), "x".into());
        assert!(validate_guest_env(&bad2).is_err());

        let mut ok = BTreeMap::new();
        ok.insert("MY_VAR_1".into(), "hello".into());
        assert!(validate_guest_env(&ok).is_ok());
    }

    #[test]
    fn allocate_loopback_port_is_at_least_1024() {
        let port = allocate_loopback_jupyter_port().unwrap();
        assert!(port >= 1024);
    }
}
