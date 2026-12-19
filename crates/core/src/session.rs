use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::secret::SecretToken;
use crate::settings::{BackendKind, CvmfsMode, GpuChoice, HomeMode, Resources, ShareMount};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct AttemptId(pub u64);

impl AttemptId {
    pub fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackendCapabilities {
    pub native_desktop: bool,
    pub jupyter: bool,
    pub focus_desktop: bool,
    pub gpu: bool,
    pub byte_progress: bool,
    pub diagnostics: bool,
    pub screenshot: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockCode {
    VirtualizationUnavailable,
    KvmPermissionDenied,
    WhpDisabled,
    UnsupportedArchitecture,
    EngineMissing,
    DaemonNotRunning,
    ImageNotVmCompatible,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    Ready,
    Blocked { code: BlockCode, hint: String },
}

impl Availability {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub app_id: String,
    pub app_title: String,
    pub image: String,
    pub version: String,
    pub backend: BackendKind,
    pub resources: Resources,
    pub storage_dir: String,
    pub shares: Vec<ShareMount>,
    pub home: HomeMode,
    pub cvmfs: CvmfsMode,
    pub cvmfs_cache_limit_bytes: u64,
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactProgress {
    pub label: String,
    pub state: String,
    pub completed_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PullProgress {
    pub phase: String,
    pub completed_bytes: u64,
    pub total_bytes: Option<u64>,
    pub rate_bytes_per_sec: Option<u64>,
    pub eta_seconds: Option<u64>,
    pub stalled: bool,
    pub artifacts: Vec<ArtifactProgress>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootPhase {
    StartingVm,
    ConnectingCvmfs,
    ConfiguringGraphics,
    StartingJupyter,
    WaitingForReadiness,
    Other(String),
}

impl BootPhase {
    pub fn label(&self) -> &str {
        match self {
            Self::StartingVm => "Starting virtual machine",
            Self::ConnectingCvmfs => "Connecting CVMFS",
            Self::ConfiguringGraphics => "Configuring graphics",
            Self::StartingJupyter => "Starting JupyterLab",
            Self::WaitingForReadiness => "Waiting for readiness",
            Self::Other(s) => s.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopSurfaceState {
    Unavailable,
    Closed,
    Opening,
    Open,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JupyterWindowState {
    Closed,
    Open,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuOutcome {
    NotApplicable,
    HardwareAccelerated { renderer: Option<String> },
    SoftwareRequested,
    SoftwareFallback { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JupyterEndpoint {
    /// Loopback URL without token query string for safe display/copy.
    pub base_url: String,
    /// Full authenticated loopback URL kept redacted.
    pub auth_url: SecretToken,
    pub token: SecretToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningSession {
    pub vm_or_container_id: String,
    pub capabilities: BackendCapabilities,
    pub jupyter: Option<JupyterEndpoint>,
    pub jupyter_window: JupyterWindowState,
    pub desktop: DesktopSurfaceState,
    pub gpu: GpuOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    UserStop,
    UserCancel,
    AppQuit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStage {
    Preflight,
    Pulling,
    Booting,
    Running,
    Stopping,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionError {
    pub code: String,
    pub message: String,
    pub phase: Option<String>,
    pub retryable: bool,
    pub gpu_related: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Session {
    #[default]
    Idle,
    Preflight {
        spec: LaunchSpec,
        attempt: AttemptId,
    },
    Pulling {
        spec: LaunchSpec,
        attempt: AttemptId,
        progress: PullProgress,
    },
    Booting {
        spec: LaunchSpec,
        attempt: AttemptId,
        phase: BootPhase,
    },
    Running {
        spec: LaunchSpec,
        attempt: AttemptId,
        running: RunningSession,
    },
    Stopping {
        spec: LaunchSpec,
        attempt: AttemptId,
        reason: StopReason,
        retry_count: u32,
    },
    Failed {
        spec: LaunchSpec,
        stage: SessionStage,
        error: SessionError,
    },
}

impl Session {
    pub fn is_active(&self) -> bool {
        !matches!(self, Self::Idle | Self::Failed { .. })
    }

    pub fn spec(&self) -> Option<&LaunchSpec> {
        match self {
            Self::Idle => None,
            Self::Preflight { spec, .. }
            | Self::Pulling { spec, .. }
            | Self::Booting { spec, .. }
            | Self::Running { spec, .. }
            | Self::Stopping { spec, .. }
            | Self::Failed { spec, .. } => Some(spec),
        }
    }

    pub fn attempt(&self) -> Option<AttemptId> {
        match self {
            Self::Idle | Self::Failed { .. } => None,
            Self::Preflight { attempt, .. }
            | Self::Pulling { attempt, .. }
            | Self::Booting { attempt, .. }
            | Self::Running { attempt, .. }
            | Self::Stopping { attempt, .. } => Some(*attempt),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Launch {
        spec: LaunchSpec,
        attempt: AttemptId,
    },
    PreflightPassed {
        attempt: AttemptId,
    },
    PullProgress {
        attempt: AttemptId,
        progress: PullProgress,
    },
    ImageReady {
        attempt: AttemptId,
        image_id: String,
    },
    BootPhaseChanged {
        attempt: AttemptId,
        phase: BootPhase,
    },
    SessionReady {
        attempt: AttemptId,
        running: RunningSession,
    },
    OpenDesktopRequested,
    DesktopOpened {
        attempt: AttemptId,
    },
    DesktopClosed {
        attempt: AttemptId,
    },
    DesktopFailed {
        attempt: AttemptId,
        message: String,
    },
    OpenJupyterWindowRequested,
    JupyterWindowClosed,
    CancelRequested,
    StopRequested(StopReason),
    ShutdownTimedOut {
        attempt: AttemptId,
    },
    Stopped {
        attempt: AttemptId,
    },
    Failed {
        attempt: AttemptId,
        error: SessionError,
    },
    BackendExitedUnexpectedly {
        attempt: AttemptId,
        diagnostic: String,
    },
    RetryRequested {
        attempt: AttemptId,
        force_software_gpu: bool,
    },
    DismissFailure,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    RunPreflight {
        spec: LaunchSpec,
        attempt: AttemptId,
    },
    PullImage {
        spec: LaunchSpec,
        attempt: AttemptId,
    },
    StartSession {
        spec: LaunchSpec,
        attempt: AttemptId,
        image_id: String,
    },
    OpenDesktop {
        attempt: AttemptId,
        vm_id: String,
        focus_if_open: bool,
    },
    OpenJupyterWindow {
        app_title: String,
        endpoint: JupyterEndpoint,
    },
    CloseJupyterWindow,
    ShutdownBackend {
        attempt: AttemptId,
        timeout_seconds: u32,
        reason: StopReason,
    },
    NotifySessionReady {
        app_title: String,
    },
    FinishAppQuit,
}

pub const MAX_SHUTDOWN_RETRIES: u32 = 4;

/// Pure, total session state reducer.
/// Events carrying a stale `AttemptId` are ignored so background pollers from a
/// cancelled or retried attempt can never corrupt the active session.
pub fn step(session: &mut Session, event: Event) -> Vec<Effect> {
    match event {
        Event::Launch { spec, attempt } => {
            if session.is_active() {
                return Vec::new();
            }
            *session = Session::Preflight {
                spec: spec.clone(),
                attempt,
            };
            vec![Effect::RunPreflight { spec, attempt }]
        }

        Event::PreflightPassed { attempt } => {
            if let Session::Preflight {
                spec,
                attempt: cur,
            } = session
                && *cur == attempt
            {
                let spec = spec.clone();
                *session = Session::Pulling {
                    spec: spec.clone(),
                    attempt,
                    progress: PullProgress::default(),
                };
                return vec![Effect::PullImage { spec, attempt }];
            }
            Vec::new()
        }

        Event::PullProgress { attempt, progress } => {
            if let Session::Pulling {
                attempt: cur,
                progress: cur_progress,
                ..
            } = session
                && *cur == attempt
            {
                *cur_progress = progress;
            }
            Vec::new()
        }

        Event::ImageReady { attempt, image_id } => {
            if let Session::Pulling {
                spec,
                attempt: cur,
                ..
            } = session
                && *cur == attempt
            {
                let spec = spec.clone();
                *session = Session::Booting {
                    spec: spec.clone(),
                    attempt,
                    phase: BootPhase::StartingVm,
                };
                return vec![Effect::StartSession {
                    spec,
                    attempt,
                    image_id,
                }];
            }
            Vec::new()
        }

        Event::BootPhaseChanged { attempt, phase } => {
            if let Session::Booting {
                attempt: cur,
                phase: cur_phase,
                ..
            } = session
                && *cur == attempt
            {
                *cur_phase = phase;
            }
            Vec::new()
        }

        Event::SessionReady {
            attempt,
            mut running,
        } => {
            if let Session::Booting {
                spec,
                attempt: cur,
                ..
            } = session
                && *cur == attempt
            {
                let spec = spec.clone();
                let mut effects = vec![Effect::NotifySessionReady {
                    app_title: spec.app_title.clone(),
                }];
                // Open the in-app Jupyter window automatically as soon as Jupyter is ready.
                if let Some(ref endpoint) = running.jupyter {
                    running.jupyter_window = JupyterWindowState::Open;
                    effects.push(Effect::OpenJupyterWindow {
                        app_title: spec.app_title.clone(),
                        endpoint: endpoint.clone(),
                    });
                }
                *session = Session::Running {
                    spec,
                    attempt,
                    running,
                };
                return effects;
            }
            Vec::new()
        }

        Event::OpenDesktopRequested => {
            if let Session::Running {
                attempt, running, ..
            } = session
                && running.capabilities.native_desktop
            {
                let focus_if_open =
                    running.capabilities.focus_desktop && running.desktop == DesktopSurfaceState::Open;
                let vm_id = running.vm_or_container_id.clone();
                let attempt = *attempt;
                if running.desktop != DesktopSurfaceState::Open {
                    running.desktop = DesktopSurfaceState::Opening;
                }
                return vec![Effect::OpenDesktop {
                    attempt,
                    vm_id,
                    focus_if_open,
                }];
            }
            Vec::new()
        }

        Event::DesktopOpened { attempt } => {
            if let Session::Running {
                attempt: cur,
                running,
                ..
            } = session
                && *cur == attempt
            {
                running.desktop = DesktopSurfaceState::Open;
            }
            Vec::new()
        }

        Event::DesktopClosed { attempt } => {
            if let Session::Running {
                attempt: cur,
                running,
                ..
            } = session
                && *cur == attempt
            {
                running.desktop = DesktopSurfaceState::Closed;
            }
            Vec::new()
        }

        Event::DesktopFailed { attempt, message } => {
            if let Session::Running {
                attempt: cur,
                running,
                ..
            } = session
                && *cur == attempt
            {
                running.desktop = DesktopSurfaceState::Failed(message);
            }
            Vec::new()
        }

        Event::OpenJupyterWindowRequested => {
            if let Session::Running { spec, running, .. } = session
                && let Some(ref endpoint) = running.jupyter
            {
                running.jupyter_window = JupyterWindowState::Open;
                return vec![Effect::OpenJupyterWindow {
                    app_title: spec.app_title.clone(),
                    endpoint: endpoint.clone(),
                }];
            }
            Vec::new()
        }

        Event::JupyterWindowClosed => {
            if let Session::Running { running, .. } = session {
                running.jupyter_window = JupyterWindowState::Closed;
            }
            Vec::new()
        }

        Event::CancelRequested => transition_to_stopping(session, StopReason::UserCancel),
        Event::StopRequested(reason) => transition_to_stopping(session, reason),

        Event::ShutdownTimedOut { attempt } => {
            if let Session::Stopping {
                spec,
                attempt: cur,
                reason,
                retry_count,
            } = session
                && *cur == attempt
            {
                if *retry_count >= MAX_SHUTDOWN_RETRIES {
                    let quit = *reason == StopReason::AppQuit;
                    if quit {
                        *session = Session::Idle;
                        return vec![Effect::CloseJupyterWindow, Effect::FinishAppQuit];
                    }
                    let spec = spec.clone();
                    *session = Session::Failed {
                        spec,
                        stage: SessionStage::Stopping,
                        error: SessionError {
                            code: "shutdown_timeout".to_owned(),
                            message: "Guest VM did not finish shutting down after repeated timeouts"
                                .to_owned(),
                            phase: Some("stopping".to_owned()),
                            retryable: true,
                            gpu_related: false,
                        },
                    };
                    return vec![Effect::CloseJupyterWindow];
                }
                *retry_count += 1;
                let timeout_seconds = (30 * (*retry_count + 1)).min(300);
                return vec![Effect::ShutdownBackend {
                    attempt,
                    timeout_seconds,
                    reason: *reason,
                }];
            }
            Vec::new()
        }

        Event::Stopped { attempt } => {
            if let Session::Stopping {
                attempt: cur,
                reason,
                ..
            } = session
                && *cur == attempt
            {
                let quit = *reason == StopReason::AppQuit;
                *session = Session::Idle;
                let mut effects = vec![Effect::CloseJupyterWindow];
                if quit {
                    effects.push(Effect::FinishAppQuit);
                }
                return effects;
            }
            Vec::new()
        }

        Event::Failed { attempt, error } => {
            // Once stopping has begun (user cancel, stop, or app quit), ignore late
            // errors from in-flight preflight/pull/boot workers so shutdown completes cleanly.
            if matches!(session, Session::Stopping { .. }) {
                return Vec::new();
            }
            let Some(cur) = session.attempt() else {
                return Vec::new();
            };
            if cur != attempt {
                return Vec::new();
            }
            let stage = current_stage(session);
            let spec = session.spec().expect("active session has spec").clone();
            *session = Session::Failed { spec, stage, error };
            vec![Effect::CloseJupyterWindow]
        }

        Event::BackendExitedUnexpectedly {
            attempt,
            diagnostic,
        } => {
            if matches!(session, Session::Stopping { .. }) {
                return Vec::new();
            }
            let Some(cur) = session.attempt() else {
                return Vec::new();
            };
            if cur != attempt {
                return Vec::new();
            }
            let stage = current_stage(session);
            let spec = session.spec().expect("active session has spec").clone();
            *session = Session::Failed {
                spec,
                stage,
                error: SessionError {
                    code: "backend_exited".to_owned(),
                    message: diagnostic,
                    phase: None,
                    retryable: true,
                    gpu_related: false,
                },
            };
            vec![Effect::CloseJupyterWindow]
        }

        Event::RetryRequested {
            attempt,
            force_software_gpu,
        } => {
            if let Session::Failed { spec, .. } = session {
                let mut spec = spec.clone();
                if force_software_gpu {
                    spec.resources.gpu = GpuChoice::Off;
                }
                *session = Session::Preflight {
                    spec: spec.clone(),
                    attempt,
                };
                return vec![Effect::RunPreflight { spec, attempt }];
            }
            Vec::new()
        }

        Event::DismissFailure => {
            if matches!(session, Session::Failed { .. }) {
                *session = Session::Idle;
            }
            Vec::new()
        }
    }
}

fn current_stage(session: &Session) -> SessionStage {
    match session {
        Session::Preflight { .. } => SessionStage::Preflight,
        Session::Pulling { .. } => SessionStage::Pulling,
        Session::Booting { .. } => SessionStage::Booting,
        Session::Running { .. } => SessionStage::Running,
        Session::Stopping { .. } => SessionStage::Stopping,
        Session::Idle | Session::Failed { .. } => SessionStage::Preflight,
    }
}

fn transition_to_stopping(session: &mut Session, reason: StopReason) -> Vec<Effect> {
    match session {
        Session::Preflight { spec, attempt }
        | Session::Pulling { spec, attempt, .. }
        | Session::Booting { spec, attempt, .. }
        | Session::Running { spec, attempt, .. } => {
            let spec = spec.clone();
            let attempt = *attempt;
            *session = Session::Stopping {
                spec,
                attempt,
                reason,
                retry_count: 0,
            };
            vec![
                Effect::CloseJupyterWindow,
                Effect::ShutdownBackend {
                    attempt,
                    timeout_seconds: 30,
                    reason,
                },
            ]
        }
        Session::Stopping {
            reason: current_reason,
            ..
        } => {
            if reason == StopReason::AppQuit {
                *current_reason = StopReason::AppQuit;
            }
            Vec::new()
        }
        Session::Idle | Session::Failed { .. } => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_spec() -> LaunchSpec {
        LaunchSpec {
            app_id: "neuroimaging".to_owned(),
            app_title: "neurodesk".to_owned(),
            image: "ghcr.io/neurodesk/neurodesktop:latest".to_owned(),
            version: "latest".to_owned(),
            backend: BackendKind::BuiltinVm,
            resources: Resources::default(),
            storage_dir: "/tmp/storage".to_owned(),
            shares: Vec::new(),
            home: HomeMode::Persistent,
            cvmfs: CvmfsMode::Stream,
            cvmfs_cache_limit_bytes: 5 << 30,
            env: BTreeMap::new(),
        }
    }

    fn sample_running() -> RunningSession {
        RunningSession {
            vm_or_container_id: "vm_1".to_owned(),
            capabilities: BackendCapabilities {
                native_desktop: true,
                jupyter: true,
                focus_desktop: true,
                gpu: true,
                byte_progress: true,
                diagnostics: true,
                screenshot: true,
            },
            jupyter: Some(JupyterEndpoint {
                base_url: "http://127.0.0.1:18888/lab".to_owned(),
                auth_url: SecretToken::new("http://127.0.0.1:18888/lab?token=abc").unwrap(),
                token: SecretToken::new("abc").unwrap(),
            }),
            jupyter_window: JupyterWindowState::Closed,
            desktop: DesktopSurfaceState::Closed,
            gpu: GpuOutcome::HardwareAccelerated {
                renderer: Some("Apple M3".to_owned()),
            },
        }
    }

    #[test]
    fn happy_path_opens_in_app_jupyter_window_and_glass_desktop() {
        let mut s = Session::Idle;
        let a1 = AttemptId(1);

        let fx = step(
            &mut s,
            Event::Launch {
                spec: sample_spec(),
                attempt: a1,
            },
        );
        assert!(matches!(s, Session::Preflight { .. }));
        assert_eq!(fx.len(), 1);

        let fx = step(&mut s, Event::PreflightPassed { attempt: a1 });
        assert!(matches!(s, Session::Pulling { .. }));
        assert!(matches!(fx.as_slice(), [Effect::PullImage { .. }]));

        let fx = step(
            &mut s,
            Event::ImageReady {
                attempt: a1,
                image_id: "img_1".to_owned(),
            },
        );
        assert!(matches!(s, Session::Booting { .. }));
        assert!(matches!(fx.as_slice(), [Effect::StartSession { .. }]));

        let fx = step(
            &mut s,
            Event::SessionReady {
                attempt: a1,
                running: sample_running(),
            },
        );
        assert!(matches!(s, Session::Running { .. }));
        assert!(fx.iter().any(|e| matches!(e, Effect::OpenJupyterWindow { .. })));

        let fx = step(&mut s, Event::OpenDesktopRequested);
        assert!(matches!(fx.as_slice(), [Effect::OpenDesktop { focus_if_open: false, .. }]));
        step(&mut s, Event::DesktopOpened { attempt: a1 });
        let fx = step(&mut s, Event::OpenDesktopRequested);
        assert!(matches!(fx.as_slice(), [Effect::OpenDesktop { focus_if_open: true, .. }]));

        // Closing Glass leaves the VM running.
        step(&mut s, Event::DesktopClosed { attempt: a1 });
        assert!(matches!(
            s,
            Session::Running {
                running: RunningSession {
                    desktop: DesktopSurfaceState::Closed,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn stale_attempt_events_are_ignored() {
        let mut s = Session::Idle;
        let a1 = AttemptId(1);
        let a2 = AttemptId(2);
        step(
            &mut s,
            Event::Launch {
                spec: sample_spec(),
                attempt: a1,
            },
        );
        step(
            &mut s,
            Event::Failed {
                attempt: a1,
                error: SessionError {
                    code: "pull_failed".to_owned(),
                    message: "boom".to_owned(),
                    phase: Some("pull".to_owned()),
                    retryable: true,
                    gpu_related: false,
                },
            },
        );
        step(
            &mut s,
            Event::RetryRequested {
                attempt: a2,
                force_software_gpu: true,
            },
        );
        // Stale event from attempt 1 must not advance attempt 2.
        let fx = step(&mut s, Event::PreflightPassed { attempt: a1 });
        assert!(fx.is_empty());
        assert!(matches!(
            s,
            Session::Preflight {
                attempt: AttemptId(2),
                ..
            }
        ));
        assert_eq!(s.spec().unwrap().resources.gpu, GpuChoice::Off);
    }

    #[test]
    fn shutdown_504_retries_with_increasing_timeout_up_to_300s() {
        let mut s = Session::Idle;
        let a1 = AttemptId(1);
        step(
            &mut s,
            Event::Launch {
                spec: sample_spec(),
                attempt: a1,
            },
        );
        let fx = step(&mut s, Event::StopRequested(StopReason::AppQuit));
        assert!(fx.iter().any(|e| matches!(
            e,
            Effect::ShutdownBackend {
                timeout_seconds: 30,
                ..
            }
        )));

        let fx = step(&mut s, Event::ShutdownTimedOut { attempt: a1 });
        assert!(matches!(
            fx.as_slice(),
            [Effect::ShutdownBackend {
                timeout_seconds: 60,
                ..
            }]
        ));

        let fx = step(&mut s, Event::Stopped { attempt: a1 });
        assert_eq!(s, Session::Idle);
        assert!(fx.iter().any(|e| matches!(e, Effect::FinishAppQuit)));
    }

    #[test]
    fn stopping_ignores_late_failed_and_exited_events() {
        let mut s = Session::Idle;
        let a1 = AttemptId(1);
        step(
            &mut s,
            Event::Launch {
                spec: sample_spec(),
                attempt: a1,
            },
        );
        step(&mut s, Event::StopRequested(StopReason::AppQuit));
        assert!(matches!(s, Session::Stopping { .. }));

        let fx = step(
            &mut s,
            Event::Failed {
                attempt: a1,
                error: SessionError {
                    code: "shutting_down".into(),
                    message: "draining".into(),
                    phase: None,
                    retryable: false,
                    gpu_related: false,
                },
            },
        );
        assert!(fx.is_empty());
        assert!(matches!(s, Session::Stopping { .. }));

        let fx = step(
            &mut s,
            Event::BackendExitedUnexpectedly {
                attempt: a1,
                diagnostic: "eof".into(),
            },
        );
        assert!(fx.is_empty());
        assert!(matches!(s, Session::Stopping { .. }));

        let fx = step(&mut s, Event::Stopped { attempt: a1 });
        assert_eq!(s, Session::Idle);
        assert!(fx.iter().any(|e| matches!(e, Effect::FinishAppQuit)));
    }

    #[test]
    fn shutdown_504_caps_retries_cleanly() {
        let mut s = Session::Idle;
        let a1 = AttemptId(1);
        step(
            &mut s,
            Event::Launch {
                spec: sample_spec(),
                attempt: a1,
            },
        );
        step(&mut s, Event::StopRequested(StopReason::UserStop));
        for _ in 0..MAX_SHUTDOWN_RETRIES {
            let fx = step(&mut s, Event::ShutdownTimedOut { attempt: a1 });
            assert!(matches!(fx.as_slice(), [Effect::ShutdownBackend { .. }]));
        }
        // Next timeout exceeds MAX_SHUTDOWN_RETRIES -> Failed(shutdown_timeout).
        step(&mut s, Event::ShutdownTimedOut { attempt: a1 });
        assert!(matches!(
            s,
            Session::Failed {
                stage: SessionStage::Stopping,
                ..
            }
        ));
    }

    #[test]
    fn stopping_upgrades_reason_to_app_quit_without_duplicate_shutdown() {
        let mut s = Session::Stopping {
            spec: sample_spec(),
            attempt: AttemptId(1),
            reason: StopReason::UserStop,
            retry_count: 0,
        };

        // AppQuit during an in-progress UserStop upgrades the stop reason without re-issuing shutdown.
        let fx = step(&mut s, Event::StopRequested(StopReason::AppQuit));
        assert!(fx.is_empty());
        assert!(matches!(
            s,
            Session::Stopping {
                reason: StopReason::AppQuit,
                ..
            }
        ));

        // When Stopped arrives, FinishAppQuit is emitted so quit cleanup never hangs.
        let fx = step(&mut s, Event::Stopped { attempt: AttemptId(1) });
        assert_eq!(s, Session::Idle);
        assert!(fx.iter().any(|e| matches!(e, Effect::FinishAppQuit)));
    }
}
