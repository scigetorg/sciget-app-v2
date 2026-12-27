use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rune::prefs::Prefs;
use rune::{AppHandle, ColorScheme, QuitCleanup, QuitReason, TextEdit, Tx};
use rune_update::machine::View as UpdaterView;
use rune_update::policy::{StartInputs, decide as decide_updater_policy, opt_in_active};
use rune_update::service::{
    Answer as UpdaterAnswer, ChannelSwitch, QuitDecision, QuitRequester,
    Snapshot as UpdaterSnapshot, Ticket as UpdaterTicket, UpdaterService,
};
use rune_update::store::{ApplyFailureKind, FailedApply};
use sciget_adapters::{
    AppLoggingInit, BUNDLED_DOMAINS_JSON, BuiltinVmDiagnostics, CatalogSource, CatalogStore,
    InstallDeliveryMode, ManualUpdateOffer, PersistedUpdateSequence, PinnedFeed, RotatingLogWriter,
    ScigetUpdateHooks, SharedManualOffer, SharedStageDeniedFallback, SharedVerifiedVersion,
    TelemetryEvent, UreqUpdateTransport, build_platform_backend, build_telemetry_event,
    build_updater_config, configured_update_pubkeys, default_ndappx_cache_dir,
    import_legacy_electron_settings, load_bundled_catalog, open_persistent_update_store,
    private_update_download_dir, resolve_ndappx_executable,
};
pub use sciget_adapters::redact_secrets;
use sciget_core::catalog::is_valid_tag;
use sciget_core::{
    ArtifactProgress, AttemptId, Availability, BackendCapabilities, BackendKind, BlockCode,
    BootPhase, Catalog, CatalogEntry, CvmfsMode, DesktopSurfaceState, Effect, Event, GpuChoice,
    GpuOutcome, HomeMode, JupyterEndpoint, JupyterWindowState, LaunchSpec, PullProgress, Resources,
    RunningSession, SecretToken, Session, SessionError, SessionStage, Settings, SettingsTab,
    StopReason, TelemetryConsent, ThemeMode, UpdateChannel, step,
};
use sciget_ndappx::TcpGlassClient;
use sciget_webview::{sanitize_url_for_recents, strip_url_for_display};
use semver::Version;

use crate::glass_host::GlassHost;
use crate::jupyter_host::JupyterHost;
use crate::runner::{
    EffectRunner, download_verified_update_async, fetch_release_tags_async, refresh_catalog_async,
};
use crate::shell::{TrayHost, post_session_ready_notification};

pub const APP_ID: &str = "org.sciget.desktop";
pub const APP_NAME: &str = "Sciget";
const MAX_LOG_LINES: usize = 200;
const PREFS_SETTINGS_KEY: &str = "settings_v1";
const PREFS_TELEMETRY_ID_KEY: &str = "anon_telemetry_id";
/// Preserved key for Stable channel so existing pre-dual-channel rollback watermarks carry over.
const PREFS_UPDATE_SEQ_STABLE_KEY: &str = "update_sequence_v1";
const PREFS_UPDATE_SEQ_BETA_KEY: &str = "update_sequence_beta_v1";

fn prefs_update_seq_key(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Stable => PREFS_UPDATE_SEQ_STABLE_KEY,
        UpdateChannel::Beta => PREFS_UPDATE_SEQ_BETA_KEY,
    }
}

/// Parameters captured when initiating an asynchronous signed update check.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckRequest {
    pub req_id: u64,
    pub channel: UpdateChannel,
    pub previous_sequence: Option<PersistedUpdateSequence>,
}

/// Cryptographically verified update offer retained independently of transient check status so
/// an offline background re-check can never wipe a known available or downloaded release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUpdateOffer {
    pub channel: UpdateChannel,
    pub version: String,
    /// Trusted GitHub release page URL derived strictly from the signed version.
    pub release_page_url: String,
    /// Pinned HTTPS release archive URL verified against `v{version}`.
    pub download_url: String,
    /// Lowercase SHA-256 hex digest covered by the Ed25519 manifest signature.
    pub sha256_hex: String,
    /// Exact archive byte length covered by the Ed25519 manifest signature.
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateCheckPhase {
    #[default]
    Idle,
    Checking,
    UpToDate {
        detail: String,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateDownloadPhase {
    #[default]
    Idle,
    Downloading {
        version: String,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    Downloaded {
        version: String,
        /// Private local path where the SHA-256 verified archive was saved.
        path: String,
        /// Trusted GitHub release page URL derived from the signed version.
        release_page_url: String,
    },
    Error {
        version: String,
        message: String,
    },
}

/// Transactional in-place self-update phase driven by `rune-update`'s `UpdaterService`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateInPlacePhase {
    #[default]
    Idle,
    Downloading {
        version: String,
        step: String,
        downloaded_bytes: u64,
        total_bytes: u64,
    },
    Ready {
        version: String,
    },
    Installing {
        version: String,
    },
    Installed {
        version: String,
    },
}

/// Decoupled update state: transient check activity cannot overwrite a verified offer, staged
/// in-place bundle, or verified manual download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateState {
    pub delivery_mode: InstallDeliveryMode,
    pub check: UpdateCheckPhase,
    pub in_place: UpdateInPlacePhase,
    pub offer: Option<VerifiedUpdateOffer>,
    pub download: UpdateDownloadPhase,
    pub apply_error: Option<String>,
    pub apply_error_version: Option<String>,
    pub last_seen_version: Option<String>,
    pub fallback_release_version: Option<String>,
    pub stage_verification_rejected: bool,
    pub acknowledged_quarantines: BTreeSet<(UpdateChannel, String)>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            delivery_mode: InstallDeliveryMode::ManualDownload {
                reason: String::new(),
            },
            check: UpdateCheckPhase::Idle,
            in_place: UpdateInPlacePhase::Idle,
            offer: None,
            download: UpdateDownloadPhase::Idle,
            apply_error: None,
            apply_error_version: None,
            last_seen_version: None,
            fallback_release_version: None,
            stage_verification_rejected: false,
            acknowledged_quarantines: BTreeSet::new(),
        }
    }
}

impl UpdateState {
    pub fn is_checking(&self) -> bool {
        matches!(self.check, UpdateCheckPhase::Checking)
    }

    pub fn is_downloading(&self) -> bool {
        matches!(self.download, UpdateDownloadPhase::Downloading { .. })
            || matches!(self.in_place, UpdateInPlacePhase::Downloading { .. })
    }

    pub fn is_in_place_ready(&self) -> bool {
        matches!(
            self.in_place,
            UpdateInPlacePhase::Ready { .. } | UpdateInPlacePhase::Installed { .. }
        )
    }

    /// Returns a compact label for the main top-bar update pill when an update is offered,
    /// downloading/staging, verified on disk, or ready to restart & apply.
    pub fn top_bar_badge_label(&self) -> Option<String> {
        match &self.in_place {
            UpdateInPlacePhase::Downloading {
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                if *total_bytes == 0 {
                    return Some("Updating…".into());
                }
                let pct = ((*downloaded_bytes as f64 / *total_bytes as f64) * 100.0)
                    .clamp(0.0, 100.0)
                    .round() as u32;
                return Some(format!("Updating {pct}%"));
            }
            UpdateInPlacePhase::Ready { version } | UpdateInPlacePhase::Installed { version } => {
                return Some(format!("Update v{version} Ready"));
            }
            UpdateInPlacePhase::Installing { version } => {
                return Some(format!("Applying v{version}…"));
            }
            UpdateInPlacePhase::Idle => {}
        }
        match &self.download {
            UpdateDownloadPhase::Downloading {
                downloaded_bytes,
                total_bytes,
                ..
            } => {
                if *total_bytes == 0 {
                    return Some("Updating…".into());
                }
                let pct = ((*downloaded_bytes as f64 / *total_bytes as f64) * 100.0)
                    .clamp(0.0, 100.0)
                    .round() as u32;
                Some(format!("Updating {pct}%"))
            }
            UpdateDownloadPhase::Downloaded { version, .. } => {
                Some(format!("Update v{version} Ready"))
            }
            UpdateDownloadPhase::Idle | UpdateDownloadPhase::Error { .. } => self
                .offer
                .as_ref()
                .map(|o| format!("Update v{}", o.version))
                .or_else(|| {
                    self.fallback_release_version
                        .as_ref()
                        .map(|v| format!("Update v{v}"))
                }),
        }
    }

    /// Syncs a live [`UpdaterSnapshot`] from `rune-update`'s `UpdaterService` into UI state.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_from_service(
        &mut self,
        snapshot: &UpdaterSnapshot,
        apply_error: Option<String>,
        manual_offer: Option<&ManualUpdateOffer>,
        verified_version: Option<&str>,
        failed_apply: Option<&FailedApply>,
        manual_check_settled: bool,
        stage_verification_rejected: bool,
    ) -> bool {
        let before = self.clone();
        let active_channel = if snapshot.channel == "beta" {
            UpdateChannel::Beta
        } else {
            UpdateChannel::Stable
        };
        if let Some(ver) = verified_version.filter(|v| !v.trim().is_empty()) {
            self.last_seen_version = Some(ver.to_owned());
        }
        // Only treat `failed_apply` as an active crash quarantine when:
        // 1. It is `ApplyFailureKind::ReplacementCrashed` (not `MechanismBlocked`),
        // 2. Its version is strictly SemVer-newer than the running version (so manually upgrading
        //    to a newer build retires stale quarantine banners), and
        // 3. It is not a prerelease crash shown on a post-0.1.0 Stable channel.
        let active_crash_quarantine = failed_apply.filter(|fa| {
            fa.kind == ApplyFailureKind::ReplacementCrashed
                && !fa.version.is_empty()
                && is_semver_strictly_newer(&fa.version, &snapshot.version)
                && !(fa.version.contains('-')
                    && active_channel == UpdateChannel::Stable
                    && !snapshot.version.starts_with("0.1.0-"))
        });
        if let Some(fa) = active_crash_quarantine {
            self.apply_error_version = Some(fa.version.clone());
        }
        if let Some(err) = apply_error {
            self.apply_error_version = active_crash_quarantine
                .map(|fa| fa.version.clone())
                .or_else(|| match &self.in_place {
                    UpdateInPlacePhase::Ready { version }
                    | UpdateInPlacePhase::Installing { version }
                    | UpdateInPlacePhase::Installed { version }
                    | UpdateInPlacePhase::Downloading { version, .. } => Some(version.clone()),
                    UpdateInPlacePhase::Idle => self.last_seen_version.clone(),
                });
            self.apply_error = Some(err);
        }

        match &snapshot.state {
            UpdaterView::Starting | UpdaterView::Idle => {}
            UpdaterView::Disabled => {
                self.in_place = UpdateInPlacePhase::Idle;
                self.stage_verification_rejected = false;
                if matches!(self.check, UpdateCheckPhase::Checking) {
                    self.check = UpdateCheckPhase::UpToDate {
                        detail: format!(
                            "v{} ({} channel — in-place updates are disabled for this build)",
                            snapshot.version,
                            active_channel.label()
                        ),
                    };
                } else {
                    self.check = UpdateCheckPhase::Idle;
                }
            }
            UpdaterView::Checking => {
                self.stage_verification_rejected = false;
                self.check = UpdateCheckPhase::Checking;
            }
            UpdaterView::UpToDate => {
                self.in_place = UpdateInPlacePhase::Idle;
                self.fallback_release_version = None;
                self.last_seen_version = None;
                self.stage_verification_rejected = false;
                if manual_check_settled {
                    // User-initiated check (or channel switch) explicitly confirmed `UpToDate`:
                    // clear any rollback banner and remember this quarantine as acknowledged on
                    // `active_channel` so the next scheduled check does not resurrect it.
                    if let Some(fa) = active_crash_quarantine {
                        self.acknowledged_quarantines
                            .insert((active_channel, fa.version.clone()));
                    }
                    self.apply_error = None;
                    self.apply_error_version = None;
                    self.apply_up_to_date(format!(
                        "You are up to date (v{}, {} channel)",
                        snapshot.version,
                        active_channel.label()
                    ));
                } else if let Some(fa) = active_crash_quarantine
                    && !self
                        .acknowledged_quarantines
                        .contains(&(active_channel, fa.version.clone()))
                {
                    // `rune-update` suppresses a crash-quarantined release as `UpToDate` on
                    // scheduled checks; preserve the rollback explanation instead of claiming
                    // the user is up to date!
                    self.apply_error_version = Some(fa.version.clone());
                    if self.apply_error.is_none() {
                        self.apply_error = Some(format!(
                            "v{} failed to start and was rolled back; click Check for Updates Now to retry",
                            fa.version
                        ));
                    }
                    self.apply_up_to_date(format!(
                        "Running v{} (v{} was rolled back — click Check for Updates Now to retry)",
                        snapshot.version, fa.version
                    ));
                } else {
                    self.apply_error = None;
                    self.apply_error_version = None;
                    self.apply_up_to_date(format!(
                        "You are up to date (v{}, {} channel)",
                        snapshot.version,
                        active_channel.label()
                    ));
                }
            }
            UpdaterView::Downloading(version) => {
                let (step, downloaded_bytes, total_bytes) = match snapshot.progress {
                    Some(p) => (p.step.as_str().to_owned(), p.downloaded, p.total),
                    None => ("downloading".to_owned(), 0, 0),
                };
                self.last_seen_version = Some(version.clone());
                self.fallback_release_version = None;
                self.stage_verification_rejected = false;
                if self
                    .apply_error_version
                    .as_deref()
                    .is_some_and(|failed_ver| failed_ver != version)
                {
                    self.apply_error = None;
                    self.apply_error_version = None;
                }
                self.check = UpdateCheckPhase::Idle;
                self.in_place = UpdateInPlacePhase::Downloading {
                    version: version.clone(),
                    step,
                    downloaded_bytes,
                    total_bytes,
                };
            }
            UpdaterView::Ready(version) => {
                self.last_seen_version = Some(version.clone());
                self.check = UpdateCheckPhase::Idle;
                self.fallback_release_version = None;
                self.stage_verification_rejected = false;
                if self
                    .apply_error_version
                    .as_deref()
                    .is_some_and(|failed_ver| failed_ver != version)
                {
                    self.apply_error = None;
                    self.apply_error_version = None;
                }
                self.in_place = UpdateInPlacePhase::Ready {
                    version: version.clone(),
                };
            }
            UpdaterView::Installing(version) => {
                self.last_seen_version = Some(version.clone());
                self.check = UpdateCheckPhase::Idle;
                self.stage_verification_rejected = false;
                self.in_place = UpdateInPlacePhase::Installing {
                    version: version.clone(),
                };
            }
            UpdaterView::Installed(version) => {
                self.last_seen_version = Some(version.clone());
                self.check = UpdateCheckPhase::Idle;
                self.fallback_release_version = None;
                self.stage_verification_rejected = false;
                self.apply_error = None;
                self.apply_error_version = None;
                self.in_place = UpdateInPlacePhase::Installed {
                    version: version.clone(),
                };
            }
            UpdaterView::DownloadRequired(version) => {
                self.last_seen_version = Some(version.clone());
                self.in_place = UpdateInPlacePhase::Idle;
                self.stage_verification_rejected = false;
                if let Some(m) = manual_offer.filter(|o| o.version == *version) {
                    self.fallback_release_version = None;
                    self.apply_offer(VerifiedUpdateOffer {
                        channel: m.channel,
                        version: m.version.clone(),
                        release_page_url: m.release_page_url.clone(),
                        download_url: m.download_url.clone(),
                        sha256_hex: m.sha256_hex.clone(),
                        size: m.size,
                    });
                } else {
                    self.check = UpdateCheckPhase::Idle;
                    self.fallback_release_version = Some(version.clone());
                }
            }
            UpdaterView::Error(message) => {
                // Never clobber an already-verified manual offer or staged in-place update.
                // Critically, NEVER synthesize a manual-download fallback here: `rune-update`
                // routes recoverable staging failures to `DownloadRequired` via
                // `FallbackAwarePlatform`, while routing verification/signature/downgrade/
                // equivocation failures strictly to `Error` so tampered assets are never offered
                // for unverified manual installation.
                if !self.is_in_place_ready() {
                    self.in_place = UpdateInPlacePhase::Idle;
                    self.fallback_release_version = None;
                }
                self.stage_verification_rejected = stage_verification_rejected;
                self.check = UpdateCheckPhase::Error(message.clone());
            }
        }

        *self != before
    }

    /// Returns `true` iff `self.offer` still matches the exact verified
    /// `(channel, version, sha256_hex, size)` of a download request (preventing a superseded or
    /// cross-channel download from hiding a newer offer).
    pub fn matches_offer(&self, expected: &VerifiedUpdateOffer) -> bool {
        self.offer.as_ref().is_some_and(|cur| {
            cur.channel == expected.channel
                && cur.version == expected.version
                && cur.sha256_hex == expected.sha256_hex
                && cur.size == expected.size
        })
    }

    /// Clears any stale check status, verified offer, and staged download/in-place state when
    /// switching release channels.
    pub fn reset_for_channel_switch(&mut self) {
        self.check = UpdateCheckPhase::Idle;
        self.offer = None;
        self.download = UpdateDownloadPhase::Idle;
        self.in_place = UpdateInPlacePhase::Idle;
        self.apply_error = None;
        self.apply_error_version = None;
        self.last_seen_version = None;
        self.fallback_release_version = None;
        self.stage_verification_rejected = false;
    }

    /// Applies a verified `UpToDate` check outcome, retiring any stale offer/download.
    pub fn apply_up_to_date(&mut self, detail: String) {
        self.offer = None;
        self.download = UpdateDownloadPhase::Idle;
        self.check = UpdateCheckPhase::UpToDate { detail };
    }

    /// Applies a newly verified `Available` offer, preserving a matching verified download for the
    /// exact same artifact identity and retiring any stale download for a different version/digest.
    pub fn apply_offer(&mut self, offer: VerifiedUpdateOffer) {
        let same_artifact = self.matches_offer(&offer);
        if !same_artifact {
            self.download = UpdateDownloadPhase::Idle;
        }
        self.offer = Some(offer);
        self.check = UpdateCheckPhase::Idle;
    }

    /// Applies a verified download completion only if `self.offer` still matches the exact signed
    /// artifact identity `(version, sha256_hex, size)` that was downloaded.
    pub fn apply_download_complete(
        &mut self,
        expected: &VerifiedUpdateOffer,
        saved_path: String,
    ) -> bool {
        if !self.matches_offer(expected) {
            return false;
        }
        self.download = UpdateDownloadPhase::Downloaded {
            version: expected.version.clone(),
            path: saved_path,
            release_page_url: expected.release_page_url.clone(),
        };
        true
    }

    /// If a previously verified download file was deleted by the user or an OS cache cleaner,
    /// fall back cleanly so the user can re-download.
    pub fn reconcile_downloaded_file_exists(&mut self) -> bool {
        if let UpdateDownloadPhase::Downloaded { path, .. } = &self.download
            && !Path::new(path).is_file()
        {
            self.download = UpdateDownloadPhase::Idle;
            return true;
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneWindow {
    Main,
    GlassDesktop,
    JupyterWindow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    EnginePicker,
    VersionPicker(String),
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
    pub catalog_store: Option<CatalogStore>,
    pub offline_banner: Option<String>,
    pub search_edit: TextEdit,
    pub selected_versions: BTreeMap<String, String>,
    pub available_versions: BTreeMap<String, Vec<String>>,
    pub custom_version_edit: TextEdit,
    pub custom_version_error: Option<String>,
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
    pub glass_host: GlassHost,
    pub tray_host: TrayHost,
    pub tray_notified: bool,
    pub running_under_rosetta: bool,
    pub update: UpdateState,
    pub update_sequences: BTreeMap<UpdateChannel, PersistedUpdateSequence>,
    pub update_check_req_id: u64,
    pub update_download_req_id: u64,
    pub last_settings_save_ok: bool,
    pub updater_service: Option<Rc<RefCell<UpdaterService>>>,
    pub manual_update_offer: SharedManualOffer,
    pub verified_update_version: SharedVerifiedVersion,
    pub stage_denied_fallback: SharedStageDeniedFallback,
    pub pending_install_ticket: Option<UpdaterTicket>,
    pub pending_check_ticket: Option<UpdaterTicket>,
    pub session_active_flag: Arc<AtomicBool>,
    pub last_failed_attempt: u64,
    pub log_writer: Option<RotatingLogWriter>,
    pub log_dir: Option<PathBuf>,
    pub log_disabled_reason: Option<String>,
    pub last_failure_snapshot: Option<String>,
    pub runner: Option<Arc<EffectRunner>>,
    pub app_handle: Option<AppHandle<AppState>>,
    pub pending_quit_cleanup: Rc<RefCell<Option<QuitCleanup>>>,
    pub prefs: Rc<RefCell<Prefs>>,
    pub telemetry_distinct_id: String,
    pub last_telemetry_event: Option<TelemetryEvent>,
    pub scene_window: SceneWindow,
}

impl fmt::Debug for AppState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppState")
            .field("session", &self.session)
            .field("overlay", &self.overlay)
            .field("settings", &self.settings)
            .field("diagnostics_open", &self.diagnostics_open)
            .field("jupyter_host", &self.jupyter_host)
            .field("glass_host", &self.glass_host)
            .field("has_runner", &self.runner.is_some())
            .finish_non_exhaustive()
    }
}

impl AppState {
    pub fn default_for_scene() -> Self {
        let catalog = load_bundled_catalog(&app_semver()).expect("bundled catalog valid");
        Self {
            catalog,
            catalog_store: None,
            offline_banner: None,
            search_edit: TextEdit::new(""),
            selected_versions: BTreeMap::new(),
            available_versions: BTreeMap::new(),
            custom_version_edit: TextEdit::new("latest"),
            custom_version_error: None,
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
            glass_host: GlassHost::default(),
            tray_host: TrayHost::default(),
            tray_notified: false,
            running_under_rosetta: false,
            update: UpdateState::default(),
            update_sequences: BTreeMap::new(),
            update_check_req_id: 0,
            update_download_req_id: 0,
            last_settings_save_ok: true,
            updater_service: None,
            manual_update_offer: Arc::new(Mutex::new(None)),
            verified_update_version: Arc::new(Mutex::new(None)),
            stage_denied_fallback: Arc::new(AtomicBool::new(false)),
            pending_install_ticket: None,
            pending_check_ticket: None,
            session_active_flag: Arc::new(AtomicBool::new(false)),
            last_failed_attempt: 0,
            log_writer: None,
            log_dir: None,
            log_disabled_reason: Some("Inactive in this session (in-memory only).".into()),
            last_failure_snapshot: None,
            runner: None,
            app_handle: None,
            pending_quit_cleanup: Rc::new(RefCell::new(None)),
            prefs: Rc::new(RefCell::new(Prefs::memory())),
            telemetry_distinct_id: "anon-session".into(),
            last_telemetry_event: None,
            scene_window: SceneWindow::Main,
        }
    }

    /// Loads persisted settings, telemetry ID, and per-channel anti-rollback sequences from `prefs`.
    pub fn load_persisted_state_from_prefs(&mut self, prefs: &mut Prefs, tx: &mut Tx) {
        if let Some(raw) = prefs.get::<String>(PREFS_SETTINGS_KEY)
            && let Ok(saved) = serde_json::from_str::<Settings>(&raw)
        {
            self.settings = saved;
            self.apply_theme_to_tx(tx);
        }
        let distinct_id = if let Some(existing) = prefs.get::<String>(PREFS_TELEMETRY_ID_KEY) {
            existing
        } else {
            let fresh = uuid::Uuid::new_v4().to_string();
            let _ = prefs.set(PREFS_TELEMETRY_ID_KEY, &fresh);
            fresh
        };
        self.update_sequences.clear();
        for channel in UpdateChannel::ALL {
            if let Some(raw_seq) = prefs.get::<String>(prefs_update_seq_key(channel))
                && let Ok(seq) = serde_json::from_str::<PersistedUpdateSequence>(&raw_seq)
                && seq.channel == channel.as_str()
            {
                self.update_sequences.insert(channel, seq);
            }
        }
        self.telemetry_distinct_id = distinct_id;
    }

    /// Loads persisted settings & disk-cached catalog for live desktop runs (never called headless).
    pub fn initialize_live_persistence(&mut self, tx: &mut Tx) {
        let mut prefs = Prefs::open(APP_ID);
        self.load_persisted_state_from_prefs(&mut prefs, tx);
        *self.prefs.borrow_mut() = prefs;

        let store = CatalogStore::new(default_ndappx_cache_dir());
        let loaded = store.load_startup(BUNDLED_DOMAINS_JSON, &app_semver());
        self.catalog = loaded.catalog.clone();
        if loaded.source == CatalogSource::DiskCache {
            self.push_log("Loaded catalog from local disk cache");
        }
        let needs_refresh = !store.is_cache_fresh();
        self.catalog_store = Some(store.clone());

        if needs_refresh && let Some(ref handle) = self.app_handle {
            refresh_catalog_async(handle.clone(), store, app_semver(), loaded.catalog);
        }
        // Scheduled startup + periodic update checks are driven off-UI by `start_update_poller`
        // after a 15 s warm-up delay so early launch network/VPN latency doesn't cause noise.
    }

    pub fn attach_logging(&mut self, init: AppLoggingInit) {
        match init.writer {
            Some(writer) => {
                let dir = init
                    .log_dir
                    .unwrap_or_else(|| writer.logs_dir().to_path_buf());
                self.log_writer = Some(writer);
                self.log_dir = Some(dir);
                self.log_disabled_reason = None;
            }
            None => {
                self.log_writer = None;
                self.log_dir = None;
                self.log_disabled_reason = Some(init.disabled_reason.unwrap_or_else(|| {
                    "Private user storage unavailable (in-memory only).".into()
                }));
            }
        }
    }

    /// Persists `self.settings` to `Prefs`. Returns `true` iff the write succeeded on durable
    /// storage (`is_persistent() && last_save_ok()`).
    pub fn save_settings(&mut self) -> bool {
        let Ok(raw) = serde_json::to_string(&self.settings) else {
            log::warn!("Failed to serialize settings");
            self.last_settings_save_ok = false;
            return false;
        };
        let durable = {
            let mut prefs = self.prefs.borrow_mut();
            let before_persistent = prefs.is_persistent();
            if let Err(err) = prefs.set(PREFS_SETTINGS_KEY, &raw) {
                log::warn!("Failed to persist settings: {err}");
                false
            } else {
                let ok = before_persistent && prefs.is_persistent() && prefs.last_save_ok();
                if !ok {
                    log::warn!("Settings saved in memory only (durable prefs storage unavailable)");
                }
                ok
            }
        };
        self.last_settings_save_ok = durable;
        durable
    }

    /// Returns the persisted anti-rollback sequence watermark for `channel`, if any.
    #[cfg(test)]
    pub fn update_sequence_for(&self, channel: UpdateChannel) -> Option<&PersistedUpdateSequence> {
        self.update_sequences.get(&channel)
    }

    /// Persists the monotonic update sequence for `channel`, never allowing rollback to a lower
    /// sequence number or equivocation at the same sequence even if overlapping checks race.
    ///
    /// Always retains the highest verified sequence in memory so a persistence failure can never
    /// allow a subsequent check in this process to accept an older sequence. Returns `Err` if
    /// durable persistence fails so callers fail closed on unpersisted anti-rollback state.
    #[cfg(test)]
    pub fn save_update_sequence(
        &mut self,
        channel: UpdateChannel,
        seq: PersistedUpdateSequence,
    ) -> Result<(), String> {
        if seq.channel != channel.as_str() {
            return Err(format!(
                "refusing to persist sequence for unexpected channel '{}' (expected '{}')",
                seq.channel,
                channel.as_str()
            ));
        }
        if let Some(cur) = self.update_sequences.get(&channel) {
            if seq.last_sequence < cur.last_sequence {
                return Err(format!(
                    "refusing to regress {} sequence {} below {}",
                    channel.as_str(),
                    seq.last_sequence,
                    cur.last_sequence
                ));
            }
            if seq.last_sequence == cur.last_sequence && seq.last_digest != cur.last_digest {
                return Err(format!(
                    "refusing to replace {} sequence {} digest (equivocation)",
                    channel.as_str(),
                    seq.last_sequence
                ));
            }
        }
        let raw = serde_json::to_string(&seq)
            .map_err(|e| format!("failed to encode update sequence: {e}"))?;
        // Advance the in-memory watermark immediately so even if durable storage is unavailable or
        // fails, this process never regresses below an already-verified sequence.
        self.update_sequences.insert(channel, seq);
        let key = prefs_update_seq_key(channel);
        let (is_persistent, persist_res, saved_ok) = {
            let mut prefs = self.prefs.borrow_mut();
            let before_persistent = prefs.is_persistent();
            let res = prefs.set(key, &raw);
            let after_persistent = prefs.is_persistent();
            let ok = prefs.last_save_ok();
            (before_persistent && after_persistent, res, ok)
        };
        if let Err(err) = persist_res {
            let msg = format!("failed to persist update sequence state: {err}");
            log::error!("{msg}");
            self.push_log(format!("Warning: {msg}"));
            return Err(msg);
        }
        if !is_persistent || !saved_ok {
            let msg = "durable update sequence storage unavailable (memory-only prefs)".to_owned();
            log::error!("{msg}");
            self.push_log(format!("Warning: {msg}"));
            return Err(msg);
        }
        Ok(())
    }

    /// Starts `rune-update`'s `UpdaterService` with Sciget's compiled-in config, pinned feed,
    /// single-stack `ureq` transport, seeded fail-closed `FileUpdateStore`, redacted log hooks,
    /// and quit-consent handoff gate.
    pub fn initialize_updater_service(&mut self) {
        let Some(handle) = self.app_handle.clone() else {
            return;
        };

        let rooted = std::env::var_os("RUNE_DIRS_ROOT").is_some();
        let harness_writes = std::env::args_os().any(|a| a == "--harness-writes");
        let opt_in = opt_in_active(
            cfg!(debug_assertions),
            false,
            std::env::var("SCIGET_UPDATE_FEED_URL")
                .or_else(|_| std::env::var("SCIGET_UPDATE_FEED_URL_STABLE"))
                .or_else(|_| std::env::var("SCIGET_UPDATE_FEED_URL_BETA"))
                .ok()
                .as_deref(),
            None,
            std::env::var("SCIGET_ALLOW_HARNESS_UPDATES").ok().as_deref(),
        );
        if !decide_updater_policy(StartInputs {
            headless: rune::is_headless(),
            rooted,
            harness_writes,
            opt_in,
        })
        .allowed()
        {
            return;
        }

        let pubkeys = configured_update_pubkeys();
        if pubkeys.is_empty() {
            return;
        }

        // Fail closed whenever durable persistence is unavailable (`Prefs::is_persistent()` or
        // private per-user updates directory missing) so rollback protection can never weaken.
        let prefs_persistent = self.prefs.borrow().is_persistent();
        let updates_dir = match private_update_download_dir() {
            Ok(dir) => dir,
            Err(err) => {
                let msg = err.to_string();
                self.push_log(format!("Updater disabled (fail-closed): {msg}"));
                self.update.check = UpdateCheckPhase::Error(msg);
                return;
            }
        };
        let legacy_seqs: Vec<PersistedUpdateSequence> =
            self.update_sequences.values().cloned().collect();
        let store = match open_persistent_update_store(
            prefs_persistent,
            Some(&updates_dir),
            &legacy_seqs,
        ) {
            Ok(s) => s,
            Err(err) => {
                let msg = err.to_string();
                self.push_log(format!("Updater disabled (fail-closed): {msg}"));
                self.update.check = UpdateCheckPhase::Error(msg);
                return;
            }
        };

        let active_channel = self.settings.effective_update_channel();
        let key_refs: Vec<&str> = pubkeys.iter().map(String::as_str).collect();
        let updater_cfg = match build_updater_config(
            env!("CARGO_PKG_VERSION"),
            updates_dir,
            &key_refs,
            active_channel,
            self.settings.auto_check_updates,
        ) {
            Ok(c) => c,
            Err(err) => {
                let msg = err.to_string();
                self.push_log(format!("Updater config invalid: {msg}"));
                self.update.check = UpdateCheckPhase::Error(msg);
                return;
            }
        };

        let feed: Arc<dyn rune_update::feed::Feed> =
            Arc::new(PinnedFeed::for_channel(active_channel));
        let transport: Arc<dyn rune_update::transport::Transport> =
            Arc::new(UreqUpdateTransport::new());

        let runner_for_handoff = self.runner.clone();
        let session_active_for_handoff = Arc::clone(&self.session_active_flag);
        let hooks: Arc<dyn rune_update::hooks::UpdateHooks> = Arc::new(ScigetUpdateHooks::new(
            self.log_writer.clone(),
            Some(Arc::new(move |_kind| {
                // Defense-in-depth gate re-check before tearing down any lingering sidecar:
                // never drop a supervisor owned by an active session.
                if session_active_for_handoff.load(Ordering::Acquire) {
                    log::warn!(
                        "updater: refusing sidecar teardown in on_before_handoff while session is active"
                    );
                    return;
                }
                // Cleanly tear down any lingering NeurodeskAppX / container sidecar before
                // spawning `--apply-update` so Windows install directory handles are released.
                if let Some(ref runner) = runner_for_handoff {
                    runner.force_drop_supervisor();
                }
            })),
        ));

        let quit_handle = handle.clone();
        let quit_requester: QuitRequester = Arc::new(move |_attempt, respond| {
            quit_handle.request_quit_then(QuitReason::Update, move |allowed| {
                respond(if allowed {
                    QuitDecision::Approved
                } else {
                    QuitDecision::Cancelled
                });
            });
        });

        let wake_handle = handle.clone();
        let waker: rune::Waker = Arc::new(move || {
            wake_handle.update_if(|state, tx| state.poll_updater(tx));
        });

        let mode_handle = handle.clone();
        let manual_offer = Arc::clone(&self.manual_update_offer);
        let verified_version = Arc::clone(&self.verified_update_version);
        let stage_denied_fallback = Arc::clone(&self.stage_denied_fallback);
        let cfg_for_platform = updater_cfg.clone();
        let store_for_platform: Arc<dyn rune_update::store::UpdateStore> = store.clone();
        let hooks_for_platform = Arc::clone(&hooks);
        let make_platform = Box::new(move || {
            let exe = std::env::current_exe().ok()?;
            let (mode, platform) = build_platform_backend(
                &exe,
                cfg_for_platform,
                feed,
                transport,
                store_for_platform,
                hooks_for_platform,
                manual_offer,
                verified_version,
                stage_denied_fallback,
            );
            mode_handle.update(move |state, _| {
                state.update.delivery_mode = mode;
            });
            Some(platform)
        });

        let service = UpdaterService::start(
            &updater_cfg,
            make_platform,
            Some(store),
            Some(hooks),
            Some(quit_requester),
            Some(waker),
        );
        self.updater_service = Some(Rc::new(RefCell::new(service)));
    }

    /// Drains `UpdaterService` messages on the UI thread, surfaces install/check ticket answers,
    /// updates UI state, and exits cleanly when a relaunch handoff has spawned `--apply-update`.
    pub fn poll_updater(&mut self, tx: &mut Tx) -> bool {
        let Some(svc_rc) = self.updater_service.clone() else {
            return false;
        };
        let install_ticket = self.pending_install_ticket;
        let check_ticket = self.pending_check_ticket;
        let (snapshot, mut apply_error, failed_apply, handoff_quit, install_answer, check_answer) = {
            let mut svc = svc_rc.borrow_mut();
            let _ = svc.poll();
            let install_ans = install_ticket.and_then(|t| svc.take_answer(t));
            let check_ans = check_ticket.and_then(|t| svc.take_answer(t));
            (
                svc.snapshot().clone(),
                svc.take_apply_error(),
                svc.failed_apply().cloned(),
                svc.take_handoff_quit(),
                install_ans,
                check_ans,
            )
        };
        if let Some(ans) = install_answer {
            self.pending_install_ticket = None;
            if let UpdaterAnswer::Installed(Err(err)) = ans
                && apply_error.is_none()
            {
                if is_cancelled_apply_error(&err) {
                    self.status_notice = Some("Update restart cancelled".into());
                } else {
                    apply_error = Some(err);
                }
            }
        }
        let manual_check_settled = check_answer.is_some();
        if manual_check_settled {
            self.pending_check_ticket = None;
        }
        if let Some(ref err) = apply_error {
            if is_cancelled_apply_error(err) {
                self.status_notice = Some("Update restart cancelled".into());
                apply_error = None;
            } else {
                self.push_log(format!("Update apply failed: {err}"));
            }
        }
        let manual_offer = self
            .manual_update_offer
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let verified_ver = self
            .verified_update_version
            .lock()
            .ok()
            .and_then(|g| g.clone());
        let stage_rejected = self.stage_denied_fallback.load(Ordering::Acquire);
        let changed = self.update.sync_from_service(
            &snapshot,
            apply_error,
            manual_offer.as_ref(),
            verified_ver.as_deref(),
            failed_apply.as_ref(),
            manual_check_settled,
            stage_rejected,
        );
        if handoff_quit {
            if self.session.is_active() {
                self.push_log(
                    "Refusing update handoff quit while an active session is running".to_owned(),
                );
                return changed;
            }
            self.push_log(format!(
                "Handed off to update supervisor for {}; exiting to apply update",
                snapshot.version
            ));
            self.jupyter_host.close();
            self.glass_host.close();
            if let Some(writer) = self.log_writer.take() {
                writer.shutdown();
            }
            tx.quit();
        }
        changed || handoff_quit
    }

    pub fn shutdown_updater_service(&mut self) {
        if let Some(svc_rc) = self.updater_service.take() {
            let mut svc = svc_rc.borrow_mut();
            if !svc.handoff_quit() {
                let _ = svc.quitting();
                svc.finish_quit();
            }
        }
    }

    pub fn has_active_supervisor(&self) -> bool {
        self.runner
            .as_ref()
            .is_some_and(|runner| runner.has_active_supervisor())
    }

    /// Returns `true` while an in-place Restart & Apply handoff is in flight.
    /// Session launches and retries are blocked while this is true so a newly started session
    /// can never race with teardown or `tx.quit()`.
    pub fn is_update_installing(&self) -> bool {
        matches!(self.update.in_place, UpdateInPlacePhase::Installing { .. })
    }

    /// Strict apply gate: background downloading/staging is allowed during active sessions, but
    /// restarting to apply an update is blocked whenever a session is active OR a live
    /// `NeurodeskAppX` supervisor process exists (which locks the Windows install directory).
    pub fn update_apply_blocked(&self) -> bool {
        self.session.is_active() || self.has_active_supervisor()
    }

    pub fn set_auto_check_updates(&mut self, enabled: bool) {
        self.settings.auto_check_updates = enabled;
        self.save_settings();
        if let Some(ref svc_rc) = self.updater_service {
            svc_rc.borrow_mut().set_auto_check_enabled(enabled);
        }
    }

    /// Explicitly selects a release channel, always persisting the explicit choice even when it
    /// matches the current build default (and allowing retry if a previous save failed). When the
    /// effective channel changes, retires any stale offer/download/staged bundle from the previous
    /// channel and switches `UpdaterService` onto the new pinned channel feed.
    pub fn set_update_channel(&mut self, channel: UpdateChannel) {
        if self.is_update_installing() {
            self.status_notice = Some(
                "An update is currently being applied — wait for restart before switching channels."
                    .into(),
            );
            return;
        }
        let prev_effective = self.settings.effective_update_channel();
        let was_explicit_same = self.settings.update_channel == Some(channel);
        if was_explicit_same && self.last_settings_save_ok {
            return;
        }
        self.settings.update_channel = Some(channel);
        let saved_durably = self.save_settings();
        if !saved_durably && self.app_handle.is_some() {
            self.status_notice = Some(
                "Release channel updated for this session, but settings could not be persisted to disk"
                    .into(),
            );
        }
        if prev_effective != channel {
            self.update_check_req_id = self.update_check_req_id.wrapping_add(1);
            self.update_download_req_id = self.update_download_req_id.wrapping_add(1);
            self.update.reset_for_channel_switch();
            if let Ok(mut slot) = self.manual_update_offer.lock() {
                *slot = None;
            }
            if let Ok(mut slot) = self.verified_update_version.lock() {
                *slot = None;
            }
            self.stage_denied_fallback.store(false, Ordering::Release);
            self.push_log(format!("Switched update channel to {}", channel.label()));
            if let Some(svc_rc) = self.updater_service.clone() {
                self.update.check = UpdateCheckPhase::Checking;
                let next_feed: Arc<dyn rune_update::feed::Feed> =
                    Arc::new(PinnedFeed::for_channel(channel));
                let (ticket, immediate_answer, snapshot, failed_apply) = {
                    let mut svc = svc_rc.borrow_mut();
                    let ticket = svc.set_feed_channel_with(
                        channel.as_str(),
                        ChannelSwitch {
                            allow_downgrade: false,
                        },
                        Some(next_feed),
                    );
                    let ans = svc.take_answer(ticket);
                    (ticket, ans, svc.snapshot().clone(), svc.failed_apply().cloned())
                };
                if immediate_answer.is_some() {
                    self.pending_check_ticket = None;
                    self.update.sync_from_service(
                        &snapshot,
                        None,
                        None,
                        None,
                        failed_apply.as_ref(),
                        true,
                        false,
                    );
                } else {
                    self.pending_check_ticket = Some(ticket);
                }
            } else {
                self.trigger_update_check();
            }
        } else if !was_explicit_same {
            self.push_log(format!(
                "Pinned update channel preference to {}",
                channel.label()
            ));
        }
    }

    /// Prepares an asynchronous update check request for the current effective channel, returning
    /// `None` if a check is already in flight.
    #[cfg(test)]
    pub fn prepare_update_check(&mut self) -> Option<UpdateCheckRequest> {
        if self.update.is_checking() {
            return None;
        }
        let channel = self.settings.effective_update_channel();
        self.update_check_req_id = self.update_check_req_id.wrapping_add(1);
        let req_id = self.update_check_req_id;
        self.update.check = UpdateCheckPhase::Checking;
        Some(UpdateCheckRequest {
            req_id,
            channel,
            previous_sequence: self.update_sequence_for(channel).cloned(),
        })
    }

    pub fn trigger_update_check(&mut self) {
        if self.update.is_checking() || self.is_update_installing() {
            return;
        }
        self.update.apply_error = None;
        self.update.apply_error_version = None;
        if let Some(svc_rc) = self.updater_service.clone() {
            self.update.check = UpdateCheckPhase::Checking;
            let (ticket, immediate_answer, snapshot, failed_apply) = {
                let mut svc = svc_rc.borrow_mut();
                let ticket = svc.check();
                let ans = svc.take_answer(ticket);
                (ticket, ans, svc.snapshot().clone(), svc.failed_apply().cloned())
            };
            if immediate_answer.is_some() {
                self.pending_check_ticket = None;
                let manual_offer = self
                    .manual_update_offer
                    .lock()
                    .ok()
                    .and_then(|g| g.clone());
                let verified_ver = self
                    .verified_update_version
                    .lock()
                    .ok()
                    .and_then(|g| g.clone());
                self.update.sync_from_service(
                    &snapshot,
                    None,
                    manual_offer.as_ref(),
                    verified_ver.as_deref(),
                    failed_apply.as_ref(),
                    true,
                    self.stage_denied_fallback.load(Ordering::Acquire),
                );
            } else {
                self.pending_check_ticket = Some(ticket);
            }
        } else {
            let channel = self.settings.effective_update_channel();
            self.update.check = UpdateCheckPhase::UpToDate {
                detail: format!(
                    "v{} ({} channel — update verification requires a live signed release build)",
                    env!("CARGO_PKG_VERSION"),
                    channel.label()
                ),
            };
        }
    }

    #[cfg(test)]
    pub fn trigger_update_apply(&mut self) {
        let mut tx = Tx::default();
        self.trigger_update_apply_with_tx(&mut tx);
    }

    /// Triggers transactional in-place Restart & Apply for a staged update (or a clean gated
    /// relaunch when the updated build is already installed on disk), strictly blocked whenever
    /// a session or `NeurodeskAppX` supervisor is active.
    pub fn trigger_update_apply_with_tx(&mut self, tx: &mut Tx) {
        if self.update_apply_blocked() {
            self.status_notice = Some(
                "Stop the active session and wait for the backend to exit before applying the update."
                    .into(),
            );
            return;
        }
        self.update.apply_error = None;
        self.update.apply_error_version = None;

        match self.update.in_place.clone() {
            UpdateInPlacePhase::Installed { version } => {
                self.push_log(format!(
                    "Restarting Sciget to finish already-installed update v{version}"
                ));
                if self.app_handle.is_none() {
                    self.status_notice = Some(format!(
                        "Restart requested to finish installed update v{version}"
                    ));
                    return;
                }
                #[cfg(target_os = "linux")]
                {
                    match relaunch_installed_linux_executable(recorded_startup_exe()) {
                        Ok(()) => {
                            self.jupyter_host.close();
                            self.glass_host.close();
                            if let Some(writer) = self.log_writer.take() {
                                writer.shutdown();
                            }
                            tx.quit();
                        }
                        Err(err) => {
                            self.push_log(format!("Update relaunch failed: {err}"));
                            self.update.apply_error = Some(err);
                            self.update.apply_error_version = Some(version);
                        }
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    self.jupyter_host.close();
                    self.glass_host.close();
                    if let Some(writer) = self.log_writer.take() {
                        writer.shutdown();
                    }
                    tx.relaunch();
                }
            }
            UpdateInPlacePhase::Ready { version } => {
                if let Some(svc_rc) = self.updater_service.clone() {
                    self.push_log(format!(
                        "Starting transactional restart & apply for v{version}"
                    ));
                    self.update.in_place = UpdateInPlacePhase::Installing {
                        version: version.clone(),
                    };
                    let (ticket, immediate_answer, mut apply_error, snapshot, failed_apply) = {
                        let mut svc = svc_rc.borrow_mut();
                        let ticket = svc.install();
                        let ans = svc.take_answer(ticket);
                        (
                            ticket,
                            ans,
                            svc.take_apply_error(),
                            svc.snapshot().clone(),
                            svc.failed_apply().cloned(),
                        )
                    };
                    if let Some(ans) = immediate_answer {
                        self.pending_install_ticket = None;
                        if let UpdaterAnswer::Installed(Err(err)) = ans
                            && apply_error.is_none()
                        {
                            if is_cancelled_apply_error(&err) {
                                self.status_notice = Some("Update restart cancelled".into());
                            } else {
                                apply_error = Some(err);
                            }
                        }
                    } else {
                        self.pending_install_ticket = Some(ticket);
                    }
                    if let Some(ref err) = apply_error {
                        if is_cancelled_apply_error(err) {
                            self.status_notice = Some("Update restart cancelled".into());
                            apply_error = None;
                        } else {
                            self.push_log(format!("Update apply failed: {err}"));
                        }
                    }
                    let manual_offer = self
                        .manual_update_offer
                        .lock()
                        .ok()
                        .and_then(|g| g.clone());
                    let verified_ver = self
                        .verified_update_version
                        .lock()
                        .ok()
                        .and_then(|g| g.clone());
                    self.update.sync_from_service(
                        &snapshot,
                        apply_error,
                        manual_offer.as_ref(),
                        verified_ver.as_deref(),
                        failed_apply.as_ref(),
                        false,
                        self.stage_denied_fallback.load(Ordering::Acquire),
                    );
                } else {
                    self.update.in_place = UpdateInPlacePhase::Installing { version };
                    self.status_notice = Some("Restart & Apply requested".into());
                }
            }
            _ => {}
        }
    }

    /// Applies an unconfigured-pubkey check completion iff `req_id` and `channel` are still active.
    #[cfg(test)]
    pub fn apply_update_check_unconfigured(&mut self, req_id: u64, channel: UpdateChannel) -> bool {
        if self.update_check_req_id != req_id || self.settings.effective_update_channel() != channel
        {
            return false;
        }
        self.update.check = UpdateCheckPhase::UpToDate {
            detail: format!(
                "v{} ({} channel — signed update verification is enabled in official release builds)",
                env!("CARGO_PKG_VERSION"),
                channel.label()
            ),
        };
        true
    }

    /// Applies a verified `UpToDate` check completion iff `req_id` and `channel` are still active.
    #[cfg(test)]
    pub fn apply_update_check_up_to_date(
        &mut self,
        req_id: u64,
        channel: UpdateChannel,
        current_version: &str,
        persisted_seq: Option<PersistedUpdateSequence>,
    ) -> bool {
        if self.update_check_req_id != req_id || self.settings.effective_update_channel() != channel
        {
            return false;
        }
        if let Some(seq) = persisted_seq
            && let Err(err) = self.save_update_sequence(channel, seq)
        {
            self.update.check = UpdateCheckPhase::Error(err);
            return true;
        }
        self.update.apply_up_to_date(format!(
            "You are up to date (v{current_version}, {} channel)",
            channel.label()
        ));
        true
    }

    /// Applies a verified `Available` check completion iff `req_id` and `channel` are still active.
    #[cfg(test)]
    pub fn apply_update_check_available(
        &mut self,
        req_id: u64,
        offer: VerifiedUpdateOffer,
        persisted_seq: Option<PersistedUpdateSequence>,
    ) -> bool {
        if self.update_check_req_id != req_id
            || self.settings.effective_update_channel() != offer.channel
        {
            return false;
        }
        if let Some(seq) = persisted_seq
            && let Err(err) = self.save_update_sequence(offer.channel, seq)
        {
            // Fail closed when anti-rollback sequence cannot be durably persisted.
            self.update.check = UpdateCheckPhase::Error(err);
            return true;
        }
        self.push_log(format!(
            "Signed {} update available: v{}",
            offer.channel.as_str(),
            offer.version
        ));
        self.update.apply_offer(offer);
        true
    }

    /// Applies an update-check error iff `req_id` and `channel` are still active, preserving any
    /// already-verified offer or downloaded archive.
    #[cfg(test)]
    pub fn apply_update_check_error(
        &mut self,
        req_id: u64,
        channel: UpdateChannel,
        message: String,
    ) -> bool {
        if self.update_check_req_id != req_id || self.settings.effective_update_channel() != channel
        {
            return false;
        }
        self.update.check = UpdateCheckPhase::Error(message);
        true
    }

    /// Applies a download progress tick iff `req_id`, active channel, and offer identity still match.
    pub fn apply_update_download_progress(
        &mut self,
        req_id: u64,
        expected: &VerifiedUpdateOffer,
        downloaded_bytes: u64,
        total_bytes: u64,
    ) -> bool {
        if self.update_download_req_id != req_id
            || self.settings.effective_update_channel() != expected.channel
            || !self.update.matches_offer(expected)
        {
            return false;
        }
        self.update.download = UpdateDownloadPhase::Downloading {
            version: expected.version.clone(),
            downloaded_bytes,
            total_bytes,
        };
        true
    }

    /// Applies a verified download completion iff `req_id`, active channel, and offer identity match.
    pub fn apply_update_download_complete_guarded(
        &mut self,
        req_id: u64,
        offer: &VerifiedUpdateOffer,
        display_path: String,
    ) -> bool {
        if self.update_download_req_id != req_id
            || self.settings.effective_update_channel() != offer.channel
        {
            return false;
        }
        if self
            .update
            .apply_download_complete(offer, display_path.clone())
        {
            self.push_log(format!(
                "Verified {} update v{} (SHA-256 matched) saved to {display_path}",
                offer.channel.as_str(),
                offer.version
            ));
            return true;
        }
        false
    }

    /// Applies a download error iff `req_id`, active channel, and offer identity still match.
    pub fn apply_update_download_error(
        &mut self,
        req_id: u64,
        offer: &VerifiedUpdateOffer,
        log_prefix: &str,
        message: String,
    ) -> bool {
        if self.update_download_req_id != req_id
            || self.settings.effective_update_channel() != offer.channel
            || !self.update.matches_offer(offer)
        {
            return false;
        }
        self.push_log(format!("{log_prefix}: {message}"));
        self.update.download = UpdateDownloadPhase::Error {
            version: offer.version.clone(),
            message,
        };
        true
    }

    pub fn trigger_update_download(&mut self) {
        if self.update.is_downloading() {
            return;
        }
        let Some(offer) = self.update.offer.clone() else {
            return;
        };

        if let Some(handle) = self.app_handle.clone() {
            self.update_download_req_id = self.update_download_req_id.wrapping_add(1);
            let req_id = self.update_download_req_id;
            self.update.download = UpdateDownloadPhase::Downloading {
                version: offer.version.clone(),
                downloaded_bytes: 0,
                total_bytes: offer.size,
            };
            self.push_log(format!(
                "Downloading & verifying SHA-256 for signed update v{}...",
                offer.version
            ));
            download_verified_update_async(handle, req_id, offer);
        } else {
            self.update.download = UpdateDownloadPhase::Downloading {
                version: offer.version,
                downloaded_bytes: 0,
                total_bytes: offer.size,
            };
        }
    }

    pub fn trigger_catalog_refresh(&mut self) {
        let store = self
            .catalog_store
            .clone()
            .unwrap_or_else(|| CatalogStore::new(default_ndappx_cache_dir()));
        if let Some(ref handle) = self.app_handle {
            self.status_notice = Some("Refreshing domain catalog…".into());
            refresh_catalog_async(
                handle.clone(),
                store,
                app_semver(),
                self.catalog.clone(),
            );
        } else {
            self.status_notice = Some("Catalog refresh requested".into());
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
        let scrubbed = redact_secrets(&line.into());
        if self.log_lines.len() >= MAX_LOG_LINES {
            self.log_lines.remove(0);
        }
        if let Some(ref writer) = self.log_writer {
            writer.write_line(&scrubbed);
        }
        self.log_lines.push(scrubbed);
    }

    /// Returns the active private disk logs directory, or `None` when disk logging is disabled.
    pub fn logs_dir(&self) -> Option<&Path> {
        self.log_dir.as_deref()
    }

    /// Returns the human-readable reason disk logging is disabled when [`Self::logs_dir`] is `None`.
    pub fn logs_disabled_reason(&self) -> &str {
        self.log_disabled_reason
            .as_deref()
            .unwrap_or("Private user storage unavailable (in-memory only).")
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
        self.save_settings();
    }

    pub fn selected_version_for(&self, entry: &CatalogEntry) -> String {
        self.selected_versions
            .get(&entry.id)
            .cloned()
            .unwrap_or_else(|| entry.default_version.clone())
    }

    pub fn preset_versions_for(&self, entry: &CatalogEntry) -> Vec<String> {
        let mut tags = Vec::new();
        tags.push(entry.default_version.clone());
        if let Some(fetched) = self.available_versions.get(&entry.id) {
            for t in fetched {
                if !tags.contains(t) {
                    tags.push(t.clone());
                }
            }
        }
        if !tags.iter().any(|t| t == "latest") {
            tags.push("latest".into());
        }
        tags.truncate(8);
        tags
    }

    pub fn open_version_picker(&mut self, id: &str) {
        let Some(entry) = self.catalog.get(id).cloned() else {
            return;
        };
        let current = self.selected_version_for(&entry);
        self.custom_version_edit = TextEdit::new(current);
        self.custom_version_error = None;
        self.overlay = Overlay::VersionPicker(entry.id.clone());

        if !self.available_versions.contains_key(&entry.id)
            && let Some(url) = entry.release_history_url.clone()
            && let Some(ref handle) = self.app_handle
        {
            fetch_release_tags_async(handle.clone(), entry.id, url);
        }
    }

    pub fn select_version(&mut self, id: &str, tag: String) {
        if is_valid_tag(&tag) {
            self.selected_versions.insert(id.to_owned(), tag);
            self.custom_version_error = None;
            self.overlay = Overlay::None;
        } else {
            self.custom_version_error = Some(format!("Invalid image tag: {tag}"));
        }
    }

    pub fn apply_custom_version(&mut self, id: &str) {
        let tag = self.custom_version_edit.text.trim().to_owned();
        if tag.is_empty() || !is_valid_tag(&tag) {
            self.custom_version_error =
                Some("Tag must contain only letters, digits, '.', '_', or '-'".into());
            return;
        }
        self.selected_versions.insert(id.to_owned(), tag);
        self.custom_version_error = None;
        self.overlay = Overlay::None;
    }

    pub fn can_launch_entry(&self, entry: &CatalogEntry) -> Result<String, &'static str> {
        let custom = self.selected_versions.get(&entry.id).map(String::as_str);
        match self.settings.default_backend {
            BackendKind::BuiltinVm => entry
                .vm_image(custom)
                .ok_or("Not yet certified for Built-in VM — switch to Docker or Podman"),
            BackendKind::Docker | BackendKind::Podman => Ok(entry.container_image(custom)),
        }
    }

    #[cfg(test)]
    pub fn launch_entry(&mut self, id: &str) {
        let mut tx = Tx::default();
        self.launch_entry_with_tx(id, &mut tx);
    }

    pub fn launch_entry_with_tx(&mut self, id: &str, tx: &mut Tx) {
        if self.is_update_installing() {
            self.status_notice = Some(
                "An update is currently being applied — wait for restart before starting a session."
                    .into(),
            );
            return;
        }
        let Some(entry) = self.catalog.get(id).cloned() else {
            return;
        };
        let Ok(image) = self.can_launch_entry(&entry) else {
            return;
        };
        let version = self.selected_version_for(&entry);
        let attempt = self.next_attempt;
        self.next_attempt = attempt.next();
        let spec = LaunchSpec {
            app_id: entry.id.clone(),
            app_title: entry.title.clone(),
            image,
            version,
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
            "Launching {} ({}) on {}",
            spec.app_title,
            spec.version,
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
        if self.is_update_installing()
            && matches!(event, Event::Launch { .. } | Event::RetryRequested { .. })
        {
            self.status_notice = Some(
                "An update is currently being applied — wait for restart before starting a session."
                    .into(),
            );
            return Vec::new();
        }
        let was_failed = matches!(self.session, Session::Failed { .. });
        let is_dismiss_failure = matches!(event, Event::DismissFailure);
        let starting_new_attempt =
            matches!(event, Event::Launch { .. } | Event::RetryRequested { .. });
        let failed_attempt_id = match &event {
            Event::Failed { attempt, .. } | Event::BackendExitedUnexpectedly { attempt, .. } => {
                attempt.0
            }
            Event::DismissFailure => self.last_failed_attempt,
            _ => 0,
        };
        let effects = step(&mut self.session, event);
        self.session_active_flag
            .store(self.session.is_active(), Ordering::Release);
        self.tray_host.sync_session(&self.session);
        // Only write a failure snapshot when the reducer actually transitions into `Session::Failed`
        // (ignoring stale/stopping errors and capturing terminal shutdown timeouts), and offload
        // disk I/O onto the bounded background log writer thread so the UI never blocks.
        let entered_failed = !was_failed && matches!(self.session, Session::Failed { .. });
        if entered_failed && failed_attempt_id != 0 {
            self.last_failed_attempt = failed_attempt_id;
        } else if is_dismiss_failure || starting_new_attempt {
            self.last_failed_attempt = 0;
        }
        let is_shutdown_timeout = matches!(
            &self.session,
            Session::Failed { error, .. } if error.code == "shutdown_timeout"
        );
        if entered_failed
            && let Session::Failed { spec, error, .. } = &self.session
            && let Some(ref writer) = self.log_writer
        {
            let diag = self.backend_diagnostics();
            let app_title = spec.app_title.clone();
            let summary = format!("[{}] {}", error.code, error.message);
            let app_logs = self.log_lines.clone();
            let on_written = self.app_handle.clone().map(|handle| {
                Box::new(move |path: std::path::PathBuf| {
                    let path_str = path.display().to_string();
                    handle.update(move |state, _| {
                        state.last_failure_snapshot = Some(path_str.clone());
                        state.push_log(format!("Saved redacted failure snapshot to {path_str}"));
                    });
                }) as Box<dyn FnOnce(std::path::PathBuf) + Send>
            });
            writer.write_failure_snapshot_async(
                app_title,
                summary,
                app_logs,
                diag.stderr_tail,
                diag.log_file_path,
                on_written,
            );
        }
        // When a launch fails or is dismissed (excluding `shutdown_timeout`, where the VM may
        // still be shutting down cleanly), cleanly retire any idle NeurodeskAppX supervisor scoped
        // to that attempt without touching any container session so Restart & Apply is unblocked.
        if (entered_failed || is_dismiss_failure)
            && !is_shutdown_timeout
            && !self.session.is_active()
            && let Some(runner) = self.runner.clone()
            && runner.has_active_supervisor()
        {
            if let Some(handle) = self.app_handle.clone() {
                let _ = rune::task::spawn("sciget-idle-supervisor-cleanup", move || {
                    runner.force_drop_idle_vm_supervisor(failed_attempt_id);
                    handle.update(|_, _| {});
                });
            } else {
                runner.force_drop_idle_vm_supervisor(failed_attempt_id);
            }
        }
        self.execute_effects(&effects, tx);
        effects
    }

    /// Attaches a connected Option 5A `ndappx-glass-v1` stream on the UI thread,
    /// opens the integrated Rune Glass Desktop window, and marks the desktop open.
    pub fn attach_glass_stream(
        &mut self,
        attempt: AttemptId,
        vm_id: &str,
        client: TcpGlassClient,
        tx: &mut Tx,
    ) {
        if self.session.attempt() != Some(attempt) {
            return;
        }
        let app_title = self
            .session
            .spec()
            .map(|sp| sp.app_title.clone())
            .unwrap_or_else(|| APP_NAME.into());
        self.glass_host
            .open_with_stream(&app_title, vm_id, client, self.app_handle.clone(), tx);
        self.push_log(format!(
            "Attached integrated Glass desktop stream for {vm_id} (Option 5A)"
        ));
        self.dispatch_with_tx(Event::DesktopOpened { attempt }, tx);
    }

    fn execute_effects(&mut self, effects: &[Effect], tx: &mut Tx) {
        let supports_desktop = match &self.session {
            Session::Running { running, .. } => running.capabilities.native_desktop,
            _ => false,
        };

        let mut background_effects = Vec::new();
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
                        false,
                        self.app_handle.clone(),
                        tx,
                    );
                }
                Effect::CloseJupyterWindow => {
                    self.jupyter_host.close_managed();
                    self.glass_host.close();
                }
                Effect::NotifySessionReady { app_title } => {
                    self.push_log(format!("{app_title} is ready"));
                    self.status_notice = Some(format!("{app_title} is ready"));
                    post_session_ready_notification(app_title);
                    self.record_telemetry_event("session_started", "ready");
                }
                Effect::FinishAppQuit => {
                    self.jupyter_host.close();
                    self.glass_host.close();
                    if let Some(writer) = self.log_writer.take() {
                        writer.shutdown();
                    }
                    if let Some(cleanup) = self.pending_quit_cleanup.borrow_mut().take() {
                        cleanup.finish();
                    }
                    tx.quit();
                }
                Effect::OpenDesktop { attempt, .. } => {
                    if self.glass_host.focus_if_open() {
                        self.dispatch_with_tx(Event::DesktopOpened { attempt: *attempt }, tx);
                    } else {
                        background_effects.push(effect.clone());
                    }
                }
                Effect::RunPreflight { .. }
                | Effect::PullImage { .. }
                | Effect::StartSession { .. }
                | Effect::ShutdownBackend { .. } => {
                    background_effects.push(effect.clone());
                }
            }
        }

        if !background_effects.is_empty()
            && let Some(ref runner) = self.runner
        {
            runner.execute_background(&background_effects);
        }
    }

    pub fn record_telemetry_event(&mut self, event_name: &str, outcome: &str) {
        let (engine, app_id, gpu_mode) = match &self.session {
            Session::Running { spec, running, .. } => {
                let gpu = match running.gpu {
                    GpuOutcome::HardwareAccelerated { .. } => "hardware",
                    GpuOutcome::SoftwareRequested => "software",
                    GpuOutcome::SoftwareFallback { .. } => "software_fallback",
                    GpuOutcome::NotApplicable => "none",
                };
                (spec.backend.label(), spec.app_id.as_str(), gpu)
            }
            _ => (self.settings.default_backend.label(), "none", "none"),
        };
        let props = [
            ("app_version", env!("CARGO_PKG_VERSION")),
            ("platform", std::env::consts::OS),
            ("arch", std::env::consts::ARCH),
            ("engine", engine),
            ("mini_app_id", app_id),
            ("outcome", outcome),
            ("gpu_mode", gpu_mode),
        ];
        if let Some(ev) = build_telemetry_event(
            self.settings.telemetry_consent,
            &self.telemetry_distinct_id,
            event_name,
            &props,
        ) {
            self.last_telemetry_event = Some(ev);
        }
    }

    pub fn connect_remote_with_tx(&mut self, tx: &mut Tx) {
        let raw = self.remote_url_edit.text.trim().to_owned();
        match sanitize_url_for_recents(&raw) {
            Ok(sanitized) => {
                self.remote_error = None;
                self.settings
                    .recent_remote_urls
                    .retain(|u| u != &sanitized);
                self.settings.recent_remote_urls.insert(0, sanitized.clone());
                self.settings.recent_remote_urls.truncate(10);
                self.save_settings();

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
                        true,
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

    pub fn pick_recent_remote(&mut self, url: &str) {
        self.remote_url_edit = TextEdit::new(url);
        self.remote_error = None;
    }

    pub fn set_default_backend(&mut self, kind: BackendKind) {
        self.settings.default_backend = kind;
        self.save_settings();
    }

    pub fn set_telemetry_consent(&mut self, consent: TelemetryConsent) {
        self.settings.telemetry_consent = consent;
        if self.overlay == Overlay::Consent {
            self.overlay = Overlay::None;
        }
        self.save_settings();
    }

    fn apply_theme_to_tx(&self, tx: &mut Tx) {
        let scheme = match self.settings.theme {
            ThemeMode::System => ColorScheme::System,
            ThemeMode::Light => ColorScheme::Light,
            ThemeMode::Dark => ColorScheme::Dark,
        };
        tx.set_color_scheme(scheme);
    }

    pub fn set_theme_with_tx(&mut self, mode: ThemeMode, tx: &mut Tx) {
        self.settings.theme = mode;
        self.apply_theme_to_tx(tx);
        self.save_settings();
    }

    pub fn adjust_cpus(&mut self, delta: i32) {
        let next = (self.settings.resources.cpus as i32 + delta).clamp(1, 32) as u32;
        self.settings.resources.cpus = next;
        self.save_settings();
    }

    pub fn adjust_memory_mib(&mut self, delta_mib: i32) {
        let next =
            (self.settings.resources.memory_mib as i32 + delta_mib).clamp(2048, 65536) as u32;
        self.settings.resources.memory_mib = next;
        self.save_settings();
    }

    pub fn set_gpu_choice(&mut self, gpu: GpuChoice) {
        self.settings.resources.gpu = gpu;
        self.save_settings();
    }

    pub fn set_storage_directory(&mut self, path: String) {
        if !path.trim().is_empty() {
            self.settings.storage_directory = path;
            self.save_settings();
        }
    }

    pub fn reset_storage_directory(&mut self) {
        self.settings.storage_directory = Settings::default().storage_directory;
        self.save_settings();
    }

    pub fn import_legacy_settings_from(&mut self, dir: &Path, tx: &mut Tx) {
        let summary = import_legacy_electron_settings(dir, &mut self.settings);
        self.apply_theme_to_tx(tx);
        self.save_settings();
        let notice = format!(
            "Read-only import: {} setting(s), {} favorite(s), {} recent URL(s)",
            summary.imported_fields.len(),
            summary.imported_favorites,
            summary.imported_recents
        );
        self.push_log(notice.clone());
        self.status_notice = Some(notice);
    }

    pub fn reset_settings(&mut self) {
        let favorites = self.settings.favorites.clone();
        let prev_channel = self.settings.effective_update_channel();
        self.settings = Settings::default();
        self.settings.favorites = favorites;
        self.save_settings();
        if self.settings.effective_update_channel() != prev_channel {
            self.update_check_req_id = self.update_check_req_id.wrapping_add(1);
            self.update_download_req_id = self.update_download_req_id.wrapping_add(1);
            self.update.reset_for_channel_switch();
            self.trigger_update_check();
        }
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
        let (gw, gh) = self.glass_host.surface_size();
        let app_logs_line = match self.logs_dir() {
            Some(dir) => format!("App logs dir: {}", dir.display()),
            None => format!("App logs: Disabled — {}", self.logs_disabled_reason()),
        };
        let mut lines = vec![
            format!("Sciget App v2 {}", env!("CARGO_PKG_VERSION")),
            format!(
                "Update channel: {}",
                self.settings.effective_update_channel().label()
            ),
            app_logs_line,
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
                "Integrated Glass stream: connected={}, frames={}, surface={}x{}",
                self.glass_host.is_connected(),
                self.glass_host.frame_count(),
                gw,
                gh
            ),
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
        if let Some(ref snap) = self.last_failure_snapshot {
            lines.push(format!("Last failure snapshot: {snap}"));
        }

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
                lines.push(redact_secrets(line));
            }
        }

        if !diag.stderr_tail.is_empty() {
            lines.push("--- NeurodeskAppX Stderr ---".into());
            for line in diag.stderr_tail.iter().rev().take(15).rev() {
                lines.push(redact_secrets(line));
            }
        }

        lines.join("\n")
    }
}

pub fn app_semver() -> Version {
    Version::new(2, 2, 0)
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
    ("catalog-rosetta", |s| {
        s.running_under_rosetta = true;
    }),
    ("catalog-update-available", |s| {
        s.update.offer = Some(VerifiedUpdateOffer {
            channel: s.settings.effective_update_channel(),
            version: "0.2.0".into(),
            release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0"
                .into(),
            download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst"
                .into(),
            sha256_hex: "0".repeat(64),
            size: 54_000_000,
        });
    }),
    ("engine-picker", |s| {
        s.overlay = Overlay::EnginePicker;
    }),
    ("version-picker", |s| {
        s.available_versions.insert(
            "neuroimaging".into(),
            vec!["2026-09-23".into(), "2026-07-11".into(), "2026-05-01".into()],
        );
        s.open_version_picker("neuroimaging");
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
        s.glass_host.seed_for_scene("neurodesk");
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
        s.glass_host.seed_for_scene("neurodesk");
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
    ("settings-updates-checking", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Updates);
        s.update.check = UpdateCheckPhase::Checking;
    }),
    ("settings-updates-available", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Updates);
        s.update.offer = Some(VerifiedUpdateOffer {
            channel: s.settings.effective_update_channel(),
            version: "0.2.0".into(),
            release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0"
                .into(),
            download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst"
                .into(),
            sha256_hex: "0".repeat(64),
            size: 54_000_000,
        });
    }),
    ("settings-updates-downloading", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Updates);
        s.update.offer = Some(VerifiedUpdateOffer {
            channel: s.settings.effective_update_channel(),
            version: "0.2.0".into(),
            release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0"
                .into(),
            download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst"
                .into(),
            sha256_hex: "0".repeat(64),
            size: 54_000_000,
        });
        s.update.download = UpdateDownloadPhase::Downloading {
            version: "0.2.0".into(),
            downloaded_bytes: 24_300_000,
            total_bytes: 54_000_000,
        };
    }),
    ("settings-updates-ready", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Updates);
        s.update.delivery_mode = InstallDeliveryMode::InPlaceManaged;
        s.update.in_place = UpdateInPlacePhase::Ready {
            version: "0.2.0".into(),
        };
    }),
    ("settings-updates-downloaded", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Updates);
        s.update.offer = Some(VerifiedUpdateOffer {
            channel: s.settings.effective_update_channel(),
            version: "0.2.0".into(),
            release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0"
                .into(),
            download_url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-darwin-aarch64.tar.zst"
                .into(),
            sha256_hex: "0".repeat(64),
            size: 54_000_000,
        });
        s.update.download = UpdateDownloadPhase::Downloaded {
            version: "0.2.0".into(),
            path: "/Users/researcher/Library/Application Support/org.sciget.desktop/updates/Sciget-darwin-aarch64.tar.zst"
                .into(),
            release_page_url: "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0"
                .into(),
        };
    }),
    ("settings-updates-error", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Updates);
        s.update.check = UpdateCheckPhase::Error("Offline — unable to reach release feed".into());
    }),
    ("settings-advanced", |s| {
        s.overlay = Overlay::Settings(SettingsTab::Advanced);
    }),
    ("remote-connect", |s| {
        s.settings.recent_remote_urls = vec!["https://play.neurodesk.org/".into()];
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
    ("glass-desktop", |s| {
        let running = sample_running(
            BackendKind::BuiltinVm,
            GpuOutcome::HardwareAccelerated {
                renderer: Some("Apple M3 Pro (VirGL)".into()),
            },
        );
        s.glass_host.seed_for_scene("neurodesk");
        s.session = Session::Running {
            spec: sample_spec(BackendKind::BuiltinVm),
            attempt: AttemptId(1),
            running,
        };
        s.scene_window = SceneWindow::GlassDesktop;
    }),
    ("jupyter-window", |s| {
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
        s.scene_window = SceneWindow::JupyterWindow;
    }),
];

static STARTUP_EXE: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Captures the executable path at startup before any in-place Linux directory swap can move
/// `/proc/self/exe` onto a deleted/renamed backup directory.
pub fn record_startup_exe() {
    let _ = STARTUP_EXE.get_or_init(|| std::env::current_exe().ok());
}

#[cfg(target_os = "linux")]
fn recorded_startup_exe() -> Option<&'static Path> {
    STARTUP_EXE
        .get_or_init(|| std::env::current_exe().ok())
        .as_deref()
}

fn is_cancelled_apply_error(msg: &str) -> bool {
    let lower = msg.trim().to_ascii_lowercase();
    lower == "update cancelled" || lower == "update canceled" || lower == "cancelled"
}

fn is_semver_strictly_newer(candidate: &str, current: &str) -> bool {
    match (Version::parse(candidate.trim()), Version::parse(current.trim())) {
        (Ok(cand), Ok(cur)) => cand > cur,
        _ => false,
    }
}

/// Resolves the replacement executable path for Linux `"Restart to Finish"` (`Installed` state).
///
/// Prefers `startup_exe` (recorded before any `RENAME_EXCHANGE` directory swap, so
/// `<root>/bin/sciget-app-v2` resolves to the newly swapped binary rather than `/proc/self/exe`
/// pointing at `… (deleted)`), falling back to `current_exe` only if it is a live regular file.
#[cfg(any(target_os = "linux", test))]
pub fn resolve_linux_relaunch_exe(
    startup_exe: Option<&Path>,
    current_exe: Option<&Path>,
) -> Result<PathBuf, String> {
    let is_valid_live_exe = |p: &Path| {
        !p.to_string_lossy().ends_with(" (deleted)")
            && std::fs::metadata(p).is_ok_and(|m| m.is_file())
    };
    if let Some(path) = startup_exe
        && is_valid_live_exe(path)
    {
        return Ok(path.to_path_buf());
    }
    if let Some(path) = current_exe
        && is_valid_live_exe(path)
    {
        return Ok(path.to_path_buf());
    }
    Err("could not locate the installed Sciget executable on disk — please reopen Sciget manually"
        .to_owned())
}

/// Spawns the swapped Linux executable with `RUNE_RELAUNCH_AFTER=<pid>` so Rune's `Handoff::init()`
/// waits for this process to exit and release its single-instance lock before starting.
#[cfg(target_os = "linux")]
fn relaunch_installed_linux_executable(startup_exe: Option<&Path>) -> Result<(), String> {
    let current = std::env::current_exe().ok();
    let exe = resolve_linux_relaunch_exe(startup_exe, current.as_deref())?;
    Command::new(&exe)
        .env("RUNE_RELAUNCH_AFTER", std::process::id().to_string())
        .env_remove("RUNE_INSTANCE_HANDED")
        .env_remove("RUNE_INSPECT_SOCKET")
        .env_remove("RUNE_INSPECT_BACKGROUND")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not relaunch {}: {e}", exe.display()))?;
    Ok(())
}
