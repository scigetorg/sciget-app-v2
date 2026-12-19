//! Executes `sciget_core::Effect` variants on worker threads via `rune::task::spawn`
//! and feeds resulting `sciget_core::Event`s back onto the UI thread (`AppHandle::update`)
//! or a test channel sink.

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rune::AppHandle;
use sciget_adapters::{
    BuiltinVmAdapter, BuiltinVmDiagnostics, PreflightOutcome, PullOutcome, ShutdownOutcome,
    StartOutcome,
};
use sciget_core::{BackendKind, Effect, Event, SessionError};

use crate::state::AppState;

/// Destination for events emitted by background `EffectRunner` worker tasks.
pub trait EventSink: Send + Sync + 'static {
    fn emit(&self, event: Event, log_line: Option<String>);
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
}

/// Executes background backend effects on Rune's worker pool (`rune::task::spawn`)
/// while tracking the active `AttemptId` so stale/cancelled pollers exit promptly.
pub struct EffectRunner {
    vm: Arc<BuiltinVmAdapter>,
    sink: Arc<dyn EventSink>,
    active_attempt: Arc<AtomicU64>,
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
        }
    }

    pub fn diagnostics(&self) -> BuiltinVmDiagnostics {
        self.vm.diagnostics()
    }

    pub fn has_active_supervisor(&self) -> bool {
        self.vm.has_active_supervisor()
    }

    pub fn force_drop_supervisor(&self) {
        self.vm.force_drop_supervisor();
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
                    spawn_worker("sciget-preflight", move || {
                        if spec.backend != BackendKind::BuiltinVm {
                            sink.emit(
                                Event::Failed {
                                    attempt,
                                    error: SessionError {
                                        code: "backend_not_implemented".into(),
                                        message: format!(
                                            "{} adapter is scheduled for M2 — switch to Built-in VM",
                                            spec.backend.label()
                                        ),
                                        phase: Some("preflight".into()),
                                        retryable: false,
                                        gpu_related: false,
                                    },
                                },
                                None,
                            );
                            return;
                        }
                        match vm.preflight() {
                            PreflightOutcome::Passed { info, backend } => {
                                let backend_name =
                                    backend.unwrap_or_else(|| "hypervisor".into());
                                let ver = info.version.as_deref().unwrap_or("unknown");
                                sink.emit(
                                    Event::PreflightPassed { attempt },
                                    Some(format!(
                                        "Preflight passed: NeurodeskAppX {ver} ({backend_name})"
                                    )),
                                );
                            }
                            PreflightOutcome::Failed(error) => {
                                let line = format!(
                                    "Preflight failed [{}]: {}",
                                    error.code, error.message
                                );
                                sink.emit(Event::Failed { attempt, error }, Some(line));
                            }
                            PreflightOutcome::BackendExited(diagnostic) => {
                                sink.emit(
                                    Event::BackendExitedUnexpectedly {
                                        attempt,
                                        diagnostic: diagnostic.clone(),
                                    },
                                    Some(diagnostic),
                                );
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
                        let outcome = vm.pull_image(&spec, |progress| {
                            if active.load(Ordering::Acquire) != attempt.0 {
                                return false;
                            }
                            sink.emit(Event::PullProgress { attempt, progress }, None);
                            true
                        });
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
                                let line =
                                    format!("Image pull failed [{}]: {}", error.code, error.message);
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
                    spawn_worker("sciget-boot", move || {
                        let outcome = vm.start_session(&spec, &image_id, |phase| {
                            if active.load(Ordering::Acquire) != attempt.0 {
                                return false;
                            }
                            let label = phase.label().to_owned();
                            sink.emit(
                                Event::BootPhaseChanged { attempt, phase },
                                Some(format!("Boot phase: {label}")),
                            );
                            true
                        });
                        match outcome {
                            StartOutcome::Ready(running) => {
                                let vm_id = running.vm_or_container_id.clone();
                                sink.emit(
                                    Event::SessionReady { attempt, running },
                                    Some(format!("Session {vm_id} is ready")),
                                );
                            }
                            StartOutcome::Cancelled => {}
                            StartOutcome::Failed(error) => {
                                let line =
                                    format!("VM boot failed [{}]: {}", error.code, error.message);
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
                    spawn_worker("sciget-desktop", move || {
                        match vm.open_desktop(&vm_id, focus_if_open) {
                            Ok(()) => sink.emit(
                                Event::DesktopOpened { attempt },
                                Some(format!("Integrated desktop ready for {vm_id}")),
                            ),
                            Err(message) => sink.emit(
                                Event::DesktopFailed {
                                    attempt,
                                    message: message.clone(),
                                },
                                Some(format!("Could not open desktop: {message}")),
                            ),
                        }
                    });
                }

                Effect::ShutdownBackend {
                    attempt,
                    timeout_seconds,
                    ..
                } => {
                    // Mark attempt inactive so any in-flight pull/boot pollers stop promptly.
                    self.active_attempt.store(0, Ordering::Release);
                    let attempt = *attempt;
                    let timeout_seconds = *timeout_seconds;
                    let vm = Arc::clone(&self.vm);
                    let sink = Arc::clone(&self.sink);
                    spawn_worker("sciget-shutdown", move || {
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

fn spawn_worker(name: &'static str, work: impl FnOnce() + Send + 'static) {
    if let Err(err) = rune::task::spawn(name, work) {
        log::error!("rune::task::spawn({name}) failed: {err}");
    }
}
