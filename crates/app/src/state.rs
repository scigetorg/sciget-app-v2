use std::collections::BTreeMap;

use rune::TextEdit;
use sciget_adapters::load_bundled_catalog;
use sciget_core::{
    ArtifactProgress, AttemptId, Availability, BackendCapabilities, BackendKind, BlockCode,
    BootPhase, Catalog, CatalogEntry, CvmfsMode, DesktopSurfaceState, Event, GpuOutcome, HomeMode,
    JupyterEndpoint, JupyterWindowState, LaunchSpec, PullProgress, Resources, RunningSession,
    SecretToken, Session, SessionError, SessionStage, Settings, SettingsTab, StopReason,
    TelemetryConsent, step,
};
use semver::Version;

pub const APP_ID: &str = "org.sciget.desktop";
pub const APP_NAME: &str = "Sciget";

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

#[derive(Debug, Clone)]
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
    pub log_drawer_open: bool,
    pub diagnostics_open: bool,
    pub log_lines: Vec<String>,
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
            log_drawer_open: false,
            diagnostics_open: false,
            log_lines: vec!["Sciget App v2 initialized".into()],
        }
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

    pub fn launch_entry(&mut self, id: &str) {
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
        self.log_lines
            .push(format!("Launching {} on {}", spec.app_title, spec.backend.label()));
        let _effects = step(&mut self.session, Event::Launch { spec, attempt });
    }

    pub fn dispatch(&mut self, event: Event) {
        let _effects = step(&mut self.session, event);
    }

    pub fn set_telemetry_consent(&mut self, consent: TelemetryConsent) {
        self.settings.telemetry_consent = consent;
        if self.overlay == Overlay::Consent {
            self.overlay = Overlay::None;
        }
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

pub const SCENES: &[(&str, fn(&mut AppState))] = &[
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
        s.session = Session::Running {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            running: sample_running(
                BackendKind::BuiltinVm,
                GpuOutcome::HardwareAccelerated {
                    renderer: Some("Apple M3 Pro (VirGL)".into()),
                },
            ),
        };
    }),
    ("running-vm-gpu-fallback", |s| {
        s.session = Session::Running {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            running: sample_running(
                BackendKind::BuiltinVm,
                GpuOutcome::SoftwareFallback {
                    reason: "Host DRM render node unavailable".into(),
                },
            ),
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
