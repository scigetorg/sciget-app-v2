use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use rune::{AppHandle, ColorScheme, QuitCleanup, TextEdit, Tx};
use sciget_adapters::{BuiltinVmDiagnostics, load_bundled_catalog, resolve_ndappx_executable};
use sciget_core::{
    ArtifactProgress, AttemptId, Availability, BackendCapabilities, BackendKind, BlockCode,
    BootPhase, Catalog, CatalogEntry, CvmfsMode, DesktopSurfaceState, Effect, Event, GpuChoice,
    GpuOutcome, HomeMode, JupyterEndpoint, JupyterWindowState, LaunchSpec, PullProgress, Resources,
    RunningSession, SecretToken, Session, SessionError, SessionStage, Settings, SettingsTab,
    StopReason, TelemetryConsent, ThemeMode, step,
};
use sciget_webview::{sanitize_url_for_recents, strip_url_for_display};
use semver::Version;

use crate::jupyter_host::JupyterHost;
use crate::runner::EffectRunner;

pub const APP_ID: &str = "org.sciget.desktop";
pub const APP_NAME: &str = "Sciget";
const MAX_LOG_LINES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    EnginePicker,
    Settings(SettingsTab),
    RemoteConnect,
    Consent,
    About,
    ConfirmStop,
    ConfirmQuit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendStatus {
    pub builtin_vm: Availability,
    pub docker: Availability,
    pub podman: Availability,
}

impl Default for BackendStatus {
    fn default() -> Self {
        Self {
            builtin_vm: Availability::Ready,
            docker: Availability::Ready,
            podman: Availability::Blocked {
                code: BlockCode::EngineMissing,
                hint: "Install Podman or use Built-in VM".into(),
            },
        }
    }
}

impl BackendStatus {
    pub fn get(&self, kind: BackendKind) -> &Availability {
        match kind {
            BackendKind::BuiltinVm => &self.builtin_vm,
            BackendKind::Docker => &self.docker,
            BackendKind::Podman => &self.podman,
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub catalog: Catalog,
    pub offline_banner: Option<String>,
    pub search_edit: TextEdit,
    pub session: Session,
    pub next_attempt: AttemptId,
    pub overlay: Overlay,
    pub settings: Settings,
    pub backends: BackendStatus,
    pub remote_url_edit: TextEdit,
    pub remote_error: Option<String>,
    pub log_drawer_open: bool,
    pub diagnostics_open: bool,
    pub diagnostics_show_logs: bool,
    pub status_notice: Option<String>,
    pub log_lines: Vec<String>,
    pub jupyter_host: JupyterHost,
    pub runner: Option<Arc<EffectRunner>>,
    pub app_handle: Option<AppHandle<AppState>>,
    pub pending_quit_cleanup: Rc<RefCell<Option<QuitCleanup>>>,
}

impl fmt::Debug for AppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("session", &self.session)
            .field("overlay", &self.overlay)
            .field("settings", &self.settings)
            .field("diagnostics_open", &self.diagnostics_open)
            .field("jupyter_host", &self.jupyter_host)
            .field("has_runner", &self.runner.is_some())
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub fn default_for_scene() -> Self {
        let catalog = load_bundled_catalog(&Version::new(2, 2, 0)).expect("bundled catalog valid");
        Self {
            catalog,
            offline_banner: None,
            search_edit: TextEdit::new(""),
            session: Session::Idle,
            next_attempt: AttemptId(1),
            overlay: Overlay::None,
            settings: Settings::default(),
            backends: BackendStatus::default(),
            remote_url_edit: TextEdit::new("https://play.neurodesk.org/"),
            remote_error: None,
            log_drawer_open: false,
            diagnostics_open: false,
            diagnostics_show_logs: false,
            status_notice: None,
            log_lines: vec!["Sciget App v2 initialized".into()],
            jupyter_host: JupyterHost::default(),
            runner: None,
            app_handle: None,
            pending_quit_cleanup: Rc::new(RefCell::new(None)),
        }
    }

    pub fn attach_runtime(
        &mut self,
        runner: Arc<EffectRunner>,
        app_handle: Option<AppHandle<AppState>>,
    ) {
        self.runner = Some(runner);
        self.app_handle = app_handle;
    }

    pub fn push_log(&mut self, line: impl Into<String>) {
        if self.log_lines.len() >= MAX_LOG_LINES {
            self.log_lines.remove(0);
        }
        self.log_lines.push(line.into());
    }

    pub fn filtered_entries(&self) -> Vec<&CatalogEntry> {
        let q = self.search_edit.text.trim().to_ascii_lowercase();
        let mut items: Vec<&CatalogEntry> = self
            .catalog
            .entries
            .iter()
            .filter(|e| {
                q.is_empty()
                    || e.title.to_ascii_lowercase().contains(&q)
                    || e.description.to_ascii_lowercase().contains(&q)
                    || e.id.to_ascii_lowercase().contains(&q)
                    || e.tags.iter().any(|t| t.to_ascii_lowercase().contains(&q))
            })
            .collect();
        items.sort_by_key(|e| {
            (
                !self.is_favorite(&e.id),
                self.can_launch_entry(e).is_err(),
                e.title.to_ascii_lowercase(),
            )
        });
        items
    }

    pub fn is_favorite(&self, id: &str) -> bool {
        self.settings.favorites.iter().any(|f| f == id)
    }

    pub fn toggle_favorite(&mut self, id: &str) {
        if let Some(pos) = self.settings.favorites.iter().position(|f| f == id) {
            self.settings.favorites.remove(pos);
        } else {
            self.settings.favorites.push(id.to_owned());
        }
    }

    pub fn can_launch_entry(&self, entry: &CatalogEntry) -> Result<String, &'static str> {
        match self.settings.default_backend {
            BackendKind::BuiltinVm => entry
                .vm_image(None)
                .ok_or("Not yet certified for Built-in VM — switch to Docker or Podman"),
            BackendKind::Docker | BackendKind::Podman => Ok(entry.container_image(None)),
        }
    }

    #[cfg(test)]
    pub fn launch_entry(&mut self, id: &str) {
        let mut tx = Tx::default();
        self.launch_entry_with_tx(id, &mut tx);
    }

    pub fn launch_entry_with_tx(&mut self, id: &str, tx: &mut Tx) {
        let Some(entry) = self.catalog.get(id).cloned() else {
            return;
        };
        let Ok(image) = self.can_launch_entry(&entry) else {
            return;
        };
        let attempt = self.next_attempt;
        self.next_attempt = attempt.next();
        let spec = LaunchSpec {
            app_id: entry.id.clone(),
            app_title: entry.title.clone(),
            image,
            version: entry.default_version.clone(),
            backend: self.settings.default_backend,
            resources: self.settings.resources.clone(),
            storage_dir: self.settings.storage_directory.clone(),
            shares: self.settings.extra_shares.clone(),
            home: self.settings.home_mode,
            cvmfs: self.settings.cvmfs_mode,
            cvmfs_cache_limit_bytes: self.settings.cvmfs_cache_limit_bytes,
            env: self.settings.custom_env.clone(),
        };
        self.push_log(format!(
            "Launching {} on {}",
            spec.app_title,
            spec.backend.label()
        ));
        self.dispatch_with_tx(Event::Launch { spec, attempt }, tx);
    }

    #[cfg(test)]
    pub fn dispatch(&mut self, event: Event) -> Vec<Effect> {
        let mut tx = Tx::default();
        self.dispatch_with_tx(event, &mut tx)
    }

    pub fn dispatch_with_tx(&mut self, event: Event, tx: &mut Tx) -> Vec<Effect> {
        let effects = step(&mut self.session, event);
        self.execute_effects(&effects, tx);
        effects
    }

    fn execute_effects(&mut self, effects: &[Effect], tx: &mut Tx) {
        let supports_desktop = match &self.session {
            Session::Running { running, .. } => running.capabilities.native_desktop,
            _ => false,
        };

        for effect in effects {
            match effect {
                Effect::OpenJupyterWindow {
                    app_title,
                    endpoint,
                } => {
                    self.jupyter_host.open(
                        app_title,
                        endpoint,
                        false,
                        supports_desktop,
                        self.app_handle.clone(),
                        tx,
                    );
                }
                Effect::CloseJupyterWindow => {
                    self.jupyter_host.close();
                }
                Effect::NotifySessionReady { app_title } => {
                    self.push_log(format!("{app_title} is ready"));
                    self.status_notice = Some(format!("{app_title} is ready"));
                }
                Effect::FinishAppQuit => {
                    self.jupyter_host.close();
                    if let Some(cleanup) = self.pending_quit_cleanup.borrow_mut().take() {
                        cleanup.finish();
                    }
                    tx.quit();
                }
                Effect::RunPreflight { .. }
                | Effect::PullImage { .. }
                | Effect::StartSession { .. }
                | Effect::OpenDesktop { .. }
                | Effect::ShutdownBackend { .. } => {}
            }
        }

        if let Some(ref runner) = self.runner {
            runner.execute_background(effects);
        }
    }

    pub fn connect_remote_with_tx(&mut self, tx: &mut Tx) {
        let raw = self.remote_url_edit.text.trim().to_owned();
        match sanitize_url_for_recents(&raw) {
            Ok(sanitized) => {
                self.remote_error = None;
                if !self.settings.recent_remote_urls.iter().any(|u| u == &sanitized) {
                    self.settings.recent_remote_urls.insert(0, sanitized.clone());
                    self.settings.recent_remote_urls.truncate(10);
                }
                if let Ok(auth_url) = SecretToken::new(&raw)
                    && let Ok(token) = SecretToken::new("remote")
                {
                    let endpoint = JupyterEndpoint {
                        base_url: sanitized.clone(),
                        auth_url,
                        token,
                    };
                    self.jupyter_host.open(
                        "Remote Jupyter",
                        &endpoint,
                        true,
                        false,
                        self.app_handle.clone(),
                        tx,
                    );
                }
                self.push_log(format!("Opened remote server in app window: {sanitized}"));
                self.overlay = Overlay::None;
            }
            Err(err) => {
                self.remote_error = Some(err.to_string());
            }
        }
    }

    pub fn set_telemetry_consent(&mut self, consent: TelemetryConsent) {
        self.settings.telemetry_consent = consent;
        if self.overlay == Overlay::Consent {
            self.overlay = Overlay::None;
        }
    }

    pub fn set_theme_with_tx(&mut self, mode: ThemeMode, tx: &mut Tx) {
        self.settings.theme = mode;
        let scheme = match mode {
            ThemeMode::System => ColorScheme::System,
            ThemeMode::Light => ColorScheme::Light,
            ThemeMode::Dark => ColorScheme::Dark,
        };
        tx.set_color_scheme(scheme);
    }

    pub fn adjust_cpus(&mut self, delta: i32) {
        let next = (self.settings.resources.cpus as i32 + delta).clamp(1, 32) as u32;
        self.settings.resources.cpus = next;
    }

    pub fn adjust_memory_mib(&mut self, delta_mib: i32) {
        let next = (self.settings.resources.memory_mib as i32 + delta_mib).clamp(2048, 65536) as u32;
        self.settings.resources.memory_mib = next;
    }

    pub fn set_gpu_choice(&mut self, gpu: GpuChoice) {
        self.settings.resources.gpu = gpu;
    }

    pub fn set_storage_directory(&mut self, path: String) {
        if !path.trim().is_empty() {
            self.settings.storage_directory = path;
        }
    }

    pub fn reset_storage_directory(&mut self) {
        self.settings.storage_directory = Settings::default().storage_directory;
    }

    pub fn reset_settings(&mut self) {
        let favorites = self.settings.favorites.clone();
        self.settings = Settings::default();
        self.settings.favorites = favorites;
        self.status_notice = Some("Settings reset to defaults".into());
    }

    /// Returns the token-free display/copy URL for the active Jupyter session.
    pub fn sanitized_jupyter_url(&self) -> Option<String> {
        if let Some(url) = self.jupyter_host.display_url() {
            return strip_url_for_display(&url).ok().or(Some(url));
        }
        if let Session::Running { running, .. } = &self.session
            && let Some(ref ep) = running.jupyter
        {
            return strip_url_for_display(&ep.base_url)
                .ok()
                .or_else(|| strip_url_for_display(ep.auth_url.expose()).ok());
        }
        None
    }

    pub fn backend_diagnostics(&self) -> BuiltinVmDiagnostics {
        if let Some(ref runner) = self.runner {
            runner.diagnostics()
        } else {
            BuiltinVmDiagnostics {
                resolved_binary: resolve_ndappx_executable().ok(),
                supervisor_running: false,
                log_file_path: None,
                stderr_tail: Vec::new(),
            }
        }
    }

    /// Builds a redacted diagnostics report guaranteed never to contain bearer or Jupyter tokens.
    pub fn redacted_diagnostics_report(&self) -> String {
        let diag = self.backend_diagnostics();
        let mut lines = vec![
            format!("Sciget App v2 {}", env!("CARGO_PKG_VERSION")),
            format!("Default backend: {}", self.settings.default_backend.label()),
            format!(
                "Resources: {} CPUs, {} MiB RAM, GPU {:?}",
                self.settings.resources.cpus,
                self.settings.resources.memory_mib,
                self.settings.resources.gpu
            ),
            format!("Storage: {}", self.settings.storage_directory),
            format!("Webview strategy: {:?}", self.jupyter_host.strategy()),
            format!(
                "NeurodeskAppX binary: {}",
                diag.resolved_binary
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "not resolved".into())
            ),
            format!(
                "NeurodeskAppX log: {}",
                diag.log_file_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".into())
            ),
        ];

        if let Session::Running { spec, running, .. } = &self.session {
            lines.push(format!("Active app: {} ({})", spec.app_title, spec.image));
            lines.push(format!("Session ID: {}", running.vm_or_container_id));
            lines.push(format!("GPU outcome: {:?}", running.gpu));
            if let Some(url) = self.sanitized_jupyter_url() {
                lines.push(format!("Jupyter URL: {url}"));
            }
        }

        if !self.log_lines.is_empty() {
            lines.push("--- Session Logs ---".into());
            for line in self.log_lines.iter().rev().take(15).rev() {
                lines.push(line.clone());
            }
        }

        if !diag.stderr_tail.is_empty() {
            lines.push("--- NeurodeskAppX Stderr ---".into());
            for line in diag.stderr_tail.iter().rev().take(15).rev() {
                lines.push(line.clone());
            }
        }

        lines.join("\n")
    }
}

pub fn sample_spec(backend: BackendKind) -> LaunchSpec {
    LaunchSpec {
        app_id: "neuroimaging".into(),
        app_title: "neurodesk".into(),
        image: match backend {
            BackendKind::BuiltinVm => "ghcr.io/neurodesk/neurodesktop:latest".into(),
            _ => "docker.io/vnmd/neurodesktop:2026-09-23".into(),
        },
        version: "latest".into(),
        backend,
        resources: Resources::default(),
        storage_dir: "~/neurodesktop-storage".into(),
        shares: Vec::new(),
        home: HomeMode::Persistent,
        cvmfs: CvmfsMode::Stream,
        cvmfs_cache_limit_bytes: 5 << 30,
        env: BTreeMap::new(),
    }
}

pub fn sample_running(backend: BackendKind, gpu: GpuOutcome) -> RunningSession {
    let vm = backend == BackendKind::BuiltinVm;
    RunningSession {
        vm_or_container_id: if vm {
            "vm_01".into()
        } else {
            "neurodesktop-1000".into()
        },
        capabilities: BackendCapabilities {
            native_desktop: vm,
            jupyter: true,
            focus_desktop: vm,
            gpu: vm,
            byte_progress: vm,
            diagnostics: vm,
            screenshot: vm,
        },
        jupyter: Some(JupyterEndpoint {
            base_url: "http://127.0.0.1:18888/lab".into(),
            auth_url: SecretToken::new("http://127.0.0.1:18888/lab?token=scene").unwrap(),
            token: SecretToken::new("scene").unwrap(),
        }),
        jupyter_window: JupyterWindowState::Open,
        desktop: if vm {
            DesktopSurfaceState::Open
        } else {
            DesktopSurfaceState::Unavailable
        },
        gpu,
    }
}

pub type SceneEntry = (&'static str, fn(&mut AppState));

pub const SCENES: &[SceneEntry] = &[
    ("catalog", |_| {}),
    ("catalog-offline", |s| {
        s.offline_banner = Some("Offline — showing bundled catalog snapshot".into());
    }),
    ("engine-picker", |s| {
        s.overlay = Overlay::EnginePicker;
    }),
    ("preflight", |s| {
        s.session = Session::Preflight {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
        };
    }),
    ("pulling", |s| {
        s.session = Session::Pulling {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            progress: PullProgress {
                phase: "downloading".into(),
                completed_bytes: 1_250_000_000,
                total_bytes: Some(3_400_000_000),
                rate_bytes_per_sec: Some(48_000_000),
                eta_seconds: Some(45),
                stalled: false,
                artifacts: vec![
                    ArtifactProgress {
                        label: "linux-kernel".into(),
                        state: "cached".into(),
                        completed_bytes: 64_000_000,
                        total_bytes: Some(64_000_000),
                    },
                    ArtifactProgress {
                        label: "ghcr.io/neurodesk/neurodesktop:latest".into(),
                        state: "downloading".into(),
                        completed_bytes: 1_186_000_000,
                        total_bytes: Some(3_336_000_000),
                    },
                ],
            },
        };
    }),
    ("booting", |s| {
        s.session = Session::Booting {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            phase: BootPhase::StartingJupyter,
        };
    }),
    ("running-vm", |s| {
        let running = sample_running(
            BackendKind::BuiltinVm,
            GpuOutcome::HardwareAccelerated {
                renderer: Some("Apple M3 Pro (VirGL)".into()),
            },
        );
        if let Some(ref ep) = running.jupyter {
            s.jupyter_host.seed_for_scene("neurodesk", ep, true);
        }
        s.session = Session::Running {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            running,
        };
    }),
    ("running-vm-gpu-fallback", |s| {
        let running = sample_running(
            BackendKind::BuiltinVm,
            GpuOutcome::SoftwareFallback {
                reason: "Host DRM render node unavailable".into(),
            },
        );
        if let Some(ref ep) = running.jupyter {
            s.jupyter_host.seed_for_scene("neurodesk", ep, true);
        }
        s.session = Session::Running {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            running,
        };
        s.diagnostics_open = true;
    }),
    ("running-docker", |s| {
        s.settings.default_backend = BackendKind::Docker;
        s.session = Session::Running {
            spec: sample_spec(BackendKind::Docker),
            attempt: AttemptId(1),
            running: sample_running(BackendKind::Docker, GpuOutcome::NotApplicable),
        };
    }),
    ("stopping", |s| {
        s.session = Session::Stopping {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            reason: StopReason::UserStop,
            retry_count: 0,
        };
    }),
    ("failed", |s| {
        s.session = Session::Failed {
            spec: sample_spec(BackendKind::BuiltinVm),
            stage: SessionStage::Booting,
            error: SessionError {
                code: "gpu_host_render_node_denied".into(),
                message: "Unable to open /dev/dri/renderD128 for VirGL acceleration".into(),
                phase: Some("configuring_graphics".into()),
                retryable: true,
                gpu_related: true,
            },
        };
    }),
    ("settings", |s| {
        s.overlay = Overlay::Settings(SettingsTab::General);
    }),
    ("settings-resources", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Resources);
    }),
    ("settings-storage", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Storage);
    }),
    ("settings-privacy", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Privacy);
    }),
    ("settings-updates", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Updates);
    }),
    ("settings-advanced", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Advanced);
    }),
    ("remote-connect", |s| {
        s.overlay = Overlay::RemoteConnect;
    }),
    ("consent", |s| {
        s.overlay = Overlay::Consent;
    }),
    ("about", |s| {
        s.overlay = Overlay::About;
    }),
    ("confirm-stop", |s| {
        s.session = Session::Running {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            running: sample_running(BackendKind::BuiltinVm, GpuOutcome::SoftwareRequested),
        };
        s.overlay = Overlay::ConfirmStop;
    }),
    ("confirm-quit", |s| {
        s.session = Session::Running {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            running: sample_running(BackendKind::BuiltinVm, GpuOutcome::SoftwareRequested),
        };
        s.overlay = Overlay::ConfirmQuit;
    }),
];
