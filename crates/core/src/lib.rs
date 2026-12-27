//! Pure domain logic for Sciget App v2.
//!
//! Zero I/O, zero Rune dependencies: every state transition, catalog validation
//! rule, secret wrapper, and container argument invariant lives here and can be
//! tested deterministically on any host.

pub mod catalog;
pub mod container;
pub mod secret;
pub mod session;
pub mod settings;

pub use catalog::{Catalog, CatalogEntry, CatalogError, VmSupport};
pub use container::{ContainerEngine, ContainerLaunchArgs, ContainerLaunchPlan};
pub use secret::{SecretError, SecretToken};
pub use session::{
    ArtifactProgress, AttemptId, Availability, BackendCapabilities, BlockCode, BootPhase,
    DesktopSurfaceState, Effect, Event, GpuOutcome, JupyterEndpoint, JupyterWindowState,
    LaunchSpec, PullProgress, RunningSession, Session, SessionError, SessionStage, StopReason,
    step,
};
pub use settings::{
    BackendKind, CvmfsMode, GpuChoice, HomeMode, Resources, Settings, SettingsTab, ShareMount,
    TelemetryConsent, ThemeMode, UpdateChannel,
};
