//! Transactional in-place self-update integration backed by `rune-update`'s [`UpdaterService`]
//! and native OS handoffs (`MacPlatform`, `WindowsPlatform`, `Linux`), plus fail-closed URL
//! pinning, single-stack `ureq` transport, sequence seeding, redacted disk logging, and graceful
//! manual/package-manager fallbacks.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rune_update::apply::ApplyHostConfig;
use rune_update::config::UpdaterConfig;
use rune_update::engine::UpdateEngine;
use rune_update::feed::ChannelSwitch;
use rune_update::feed::{
    CheckCtx, Feed, FeedCandidate, FeedOutcome, StaticJsonFeed, VersionPolicy, allowed_update_url,
    is_loopback_http, requires_https,
};
use rune_update::hooks::{ExternalOpen, HandoffKind, ProfileLease, UpdateHooks};
use rune_update::machine::Target;
use rune_update::model::{
    BuildChannel, DeliveryMode, InstallKind, LinuxPkgKind, TargetArch, TargetOs, TargetPlatform,
    UpdateError,
};
use rune_update::platform::{Platform, Report};
use rune_update::store::{FileUpdateStore, UpdateStore};
use rune_update::transport::{HttpRequest, HttpResponse, Transport, TransportError};
use rune_update::trust::{MacTeamPolicy, SignatureMode, TrustPolicy, WindowsPublisherPolicy};
use url::Url;

use crate::logging::{RotatingLogWriter, private_app_data_dir, redact_secrets};
#[cfg(target_os = "linux")]
use crate::updater::{LinuxInstallKind, linux_install_kind_for_exe};
use crate::updater::{
    PersistedUpdateSequence, RELEASE_DOWNLOAD_BASE_URL, RELEASE_TAG_BASE_URL, UPDATE_APP_ID,
    UPDATE_ARTIFACT_ID, UPDATE_CHANNEL, UpdateChannel, UpdateCheckError, build_channel_label,
    configured_update_feed_url_for_channel, current_target_key, decode_ed25519_public_keys,
    is_safe_archive_filename, private_update_download_dir, validate_pinned_download_url,
};

/// Reverse-DNS bundle / application identifier shared across macOS, Windows, and Linux.
pub const APP_BUNDLE_ID: &str = "org.sciget.desktop";
/// Custom `Info.plist` key carrying full SemVer prereleases (e.g. `0.1.0-alpha.6`) on macOS.
pub const MACOS_VERSION_KEY: &str = "ScigetFullVersion";
/// NSIS-generated files inside the Windows install directory preserved across directory swaps.
pub const WINDOWS_NSIS_PRESERVE_FILES: &[&str] = &["Uninstall.exe", "sciget.ico"];
/// Relative path to `NeurodeskAppX` inside managed Linux unpacked installs (`<root>/share/sciget/NeurodeskAppX`).
pub const LINUX_BUNDLED_NDAPPX_REL: &str = "share/sciget/NeurodeskAppX";

/// Compile-time Apple Developer Team ID override for macOS release builds (optional).
const COMPILED_APPLE_TEAM_ID: Option<&str> = option_env!("SCIGET_APPLE_TEAM_ID");
/// Compile-time Windows Authenticode publisher CN override for Windows release builds (optional).
const COMPILED_WINDOWS_PUBLISHER: Option<&str> = option_env!("SCIGET_WINDOWS_PUBLISHER");

/// How updates are delivered for the currently running installation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallDeliveryMode {
    /// True transactional in-place self-replacement via `rune-update`'s OS handoff supervisor.
    InPlaceManaged,
    /// Verified manual archive download + release page fallback (e.g. unsigned/dev macOS build,
    /// portable Windows ZIP extract, Linux AppImage or unmanaged tarball extract).
    ManualDownload { reason: String },
    /// Externally managed by an OS package manager (`.deb`, `.rpm`, Flatpak, Snap, Nix).
    PackageManaged { manager: &'static str },
}

/// Cryptographically verified offer surfaced by [`ManualFallbackPlatform`] so non-in-place
/// installations retain verified SHA-256 archive downloads alongside `UpdaterService`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualUpdateOffer {
    pub channel: UpdateChannel,
    pub version: String,
    pub sequence: u64,
    pub release_page_url: String,
    pub download_url: String,
    pub sha256_hex: String,
    pub size: u64,
}

/// Shared handle populated by [`ManualFallbackPlatform`] when a verified manual offer is found.
pub type SharedManualOffer = Arc<Mutex<Option<ManualUpdateOffer>>>;

/// Shared handle recording the latest Ed25519-verified offered version from [`Platform::check`]
/// so the UI can always offer a pinned `"Open Release Page"` fallback if in-place staging fails.
pub type SharedVerifiedVersion = Arc<Mutex<Option<String>>>;

/// Shared flag recording whether the most recent [`Platform::stage`] error denied external
/// fallback (`!stage_allows_external_fallback()`), i.e., a security/verification/rollback
/// rejection where the UI must warn the user not to install manually.
pub type SharedStageDeniedFallback = Arc<AtomicBool>;

/// Single-HTTP-stack `rune_update::transport::Transport` backed by `ureq`.
///
/// Avoids compiling `rune-update`'s optional `net` feature (duplicate TLS stack) while preserving
/// strict HTTPS-only enforcement (with debug-only loopback HTTP for tests), bounded redirects,
/// and streaming zero-copy response bodies.
#[derive(Debug, Clone, Default)]
pub struct UreqUpdateTransport {
    max_redirects: u32,
}

impl UreqUpdateTransport {
    pub fn new() -> Self {
        Self { max_redirects: 5 }
    }
}

impl Transport for UreqUpdateTransport {
    fn get(&self, req: &HttpRequest) -> Result<HttpResponse, TransportError> {
        if !allowed_update_url(&req.url) {
            return Err(TransportError::Policy(format!(
                "refusing disallowed update URL: {}",
                req.url
            )));
        }

        let https_only = requires_https(&req.url);
        let timeout = req.timeout.unwrap_or(Duration::from_secs(60));
        let config = ureq::Agent::config_builder()
            .https_only(https_only)
            .max_redirects(self.max_redirects)
            .timeout_global(Some(timeout))
            .http_status_as_error(false)
            .build();
        let agent = ureq::Agent::new_with_config(config);

        let mut builder = agent.get(&req.url);
        for (name, value) in &req.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }

        let resp = builder.call().map_err(map_ureq_error)?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_owned(), val.to_owned()))
            })
            .collect();
        let body = Box::new(resp.into_body().into_reader());
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

fn map_ureq_error(err: ureq::Error) -> TransportError {
    match err {
        ureq::Error::TooManyRedirects => {
            TransportError::RedirectRefused("update request exceeded redirect limit".into())
        }
        ureq::Error::RequireHttpsOnly(uri) => {
            TransportError::RedirectRefused(format!("refusing non-HTTPS redirect to {uri}"))
        }
        ureq::Error::Tls(detail) => TransportError::Tls(detail.to_string()),
        ureq::Error::Io(io_err) => TransportError::Io(io_err.to_string()),
        other => TransportError::Network(other.to_string()),
    }
}

/// [`Feed`] decorator enforcing Sciget's strict download URL pinning on primary payloads,
/// fallback payloads, binary delta patches, external delivery links, and external artifact URLs,
/// while stripping unsigned manifest `notes`.
pub struct PinnedFeed {
    inner: Arc<dyn Feed>,
    allow_loopback_http: bool,
}

impl fmt::Debug for PinnedFeed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedFeed")
            .field("inner_id", &self.inner.id())
            .field("allow_loopback_http", &self.allow_loopback_http)
            .finish()
    }
}

impl PinnedFeed {
    /// Wraps any [`Feed`] with strict URL pinning.
    ///
    /// `allow_loopback_http` is honored ONLY in `cfg(debug_assertions)` builds; release builds
    /// unconditionally enforce `https://github.com/scigetorg/sciget-app-v2/releases/download/v<ver>/<file>`.
    pub fn wrap(inner: Arc<dyn Feed>, allow_loopback_http: bool) -> Self {
        Self {
            inner,
            allow_loopback_http: cfg!(debug_assertions) && allow_loopback_http,
        }
    }

    /// Builds a pinned `StaticJsonFeed` for `manifest_url` locked to `sciget-app-v2 / desktop / <channel>`.
    pub fn for_manifest_url_and_channel(manifest_url: &str, channel: UpdateChannel) -> Self {
        let static_feed = StaticJsonFeed::new(manifest_url)
            .with_id("sciget-pinned-static-json")
            .with_version_policy(VersionPolicy::SemverNewer)
            .with_expected_identity(UPDATE_APP_ID, UPDATE_ARTIFACT_ID, channel.as_str());
        let allow_loopback = cfg!(debug_assertions) && is_loopback_http(manifest_url);
        Self::wrap(Arc::new(static_feed), allow_loopback)
    }

    /// Builds a pinned `StaticJsonFeed` for the canonical signed feed of `channel`.
    pub fn for_channel(channel: UpdateChannel) -> Self {
        let url = configured_update_feed_url_for_channel(channel);
        Self::for_manifest_url_and_channel(&url, channel)
    }

    /// Builds a pinned `StaticJsonFeed` for `manifest_url` locked to `sciget-app-v2 / desktop / stable`.
    pub fn for_manifest_url(manifest_url: &str) -> Self {
        Self::for_manifest_url_and_channel(manifest_url, UpdateChannel::Stable)
    }

    fn validate_url_for_version(&self, url: &str, version: &str) -> Result<(), UpdateError> {
        if self.allow_loopback_http && is_safe_debug_loopback_url(url) {
            return Ok(());
        }
        validate_pinned_download_url(url, version)
            .map_err(|err| UpdateError::verification(err.to_string()))
    }

    fn validate_candidate(&self, cand: &mut FeedCandidate) -> Result<(), UpdateError> {
        let version = cand.offer.version.clone();
        if let DeliveryMode::ExternalDownload { ref url } = cand.offer.delivery {
            self.validate_url_for_version(url, &version)?;
        }
        if let Some(ref payload) = cand.offer.payload {
            self.validate_url_for_version(&payload.url, &version)?;
            for patch in &payload.deltas {
                self.validate_url_for_version(&patch.url, &version)?;
            }
        }
        if let Some(ref fallback) = cand.fallback {
            self.validate_url_for_version(&fallback.url, &version)?;
            for patch in &fallback.deltas {
                self.validate_url_for_version(&patch.url, &version)?;
            }
        }
        // Never surface unsigned `notes` from the JSON manifest to the UI.
        cand.offer.notes = None;
        Ok(())
    }

    fn validate_external_artifact_url(&self, url: &str) -> bool {
        if self.allow_loopback_http && is_safe_debug_loopback_url(url) {
            return true;
        }
        is_pinned_release_asset_url(url)
    }
}

impl Feed for PinnedFeed {
    fn id(&self) -> &str {
        self.inner.id()
    }

    fn check(&self, ctx: &CheckCtx<'_>) -> Result<FeedOutcome, UpdateError> {
        match self.inner.check(ctx)? {
            FeedOutcome::Available(mut cand) => {
                self.validate_candidate(&mut cand)?;
                Ok(FeedOutcome::Available(cand))
            }
            other => Ok(other),
        }
    }

    fn external_artifact_url(&self, ctx: &CheckCtx<'_>, target_slug: &str) -> Option<String> {
        let url = self.inner.external_artifact_url(ctx, target_slug)?;
        self.validate_external_artifact_url(&url).then_some(url)
    }

    fn with_channel(
        &self,
        channel: &str,
        version_policy: VersionPolicy,
    ) -> Option<Arc<dyn Feed>> {
        let target_channel = match channel {
            "stable" => Some(UpdateChannel::Stable),
            "beta" => Some(UpdateChannel::Beta),
            _ => None,
        };
        if let Some(ch) = target_channel {
            let url = configured_update_feed_url_for_channel(ch);
            let static_feed = StaticJsonFeed::new(&url)
                .with_id("sciget-pinned-static-json")
                .with_version_policy(version_policy)
                .with_expected_identity(UPDATE_APP_ID, UPDATE_ARTIFACT_ID, ch.as_str());
            let allow_loopback =
                self.allow_loopback_http || (cfg!(debug_assertions) && is_loopback_http(&url));
            return Some(Arc::new(Self::wrap(Arc::new(static_feed), allow_loopback)));
        }
        let next = self.inner.with_channel(channel, version_policy)?;
        Some(Arc::new(Self::wrap(next, self.allow_loopback_http)))
    }
}

fn is_safe_debug_loopback_url(raw: &str) -> bool {
    #[cfg(debug_assertions)]
    {
        if !is_loopback_http(raw) {
            return false;
        }
        if let Ok(parsed) = Url::parse(raw)
            && parsed.scheme() == "http"
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && let Some(filename) = parsed.path_segments().and_then(|mut s| s.next_back())
            && is_safe_archive_filename(filename)
        {
            return true;
        }
        false
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = raw;
        false
    }
}

/// Validates that `raw` is a pinned HTTPS release asset under `RELEASE_DOWNLOAD_BASE_URL`
/// (`.../releases/download/v<ver>/<safe_filename>`) with no query, fragment, or traversal.
pub fn is_pinned_release_asset_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" || parsed.query().is_some() || parsed.fragment().is_some() {
        return false;
    }
    let Some(rest) = raw.strip_prefix(RELEASE_DOWNLOAD_BASE_URL) else {
        return false;
    };
    let Some((tag, filename)) = rest.split_once('/') else {
        return false;
    };
    let Some(ver) = tag.strip_prefix('v') else {
        return false;
    };
    !ver.is_empty()
        && semver::Version::parse(ver).is_ok()
        && is_safe_archive_filename(filename)
}

/// Validates that `raw` is a pinned Sciget GitHub release tag or download URL (or loopback HTTP
/// strictly in debug builds).
pub fn is_allowed_external_release_url(raw: &str) -> bool {
    if is_pinned_release_asset_url(raw) {
        return true;
    }
    if let Ok(parsed) = Url::parse(raw)
        && parsed.scheme() == "https"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && let Some(tag) = raw.strip_prefix(RELEASE_TAG_BASE_URL)
        && let Some(ver) = tag.strip_prefix('v')
        && !ver.is_empty()
        && !ver.contains(['/', '\\'])
        && semver::Version::parse(ver).is_ok()
    {
        return true;
    }
    #[cfg(debug_assertions)]
    if is_safe_debug_loopback_url(raw) {
        return true;
    }
    false
}

/// Seeds `rune-update`'s persistent [`UpdateStore`] from the legacy `update_sequence_v1`
/// preference on first run without ever regressing a higher sequence already persisted in `store`.
pub fn seed_update_store_sequence(
    store: &dyn UpdateStore,
    legacy_seq: Option<&PersistedUpdateSequence>,
    channel: &str,
) -> Result<(), UpdateError> {
    store.modify(&mut |data| {
        let mut dirty = data.seed_legacy_sequence(channel);
        if let Some(seq) = legacy_seq
            && seq.channel == channel
            && seq.last_sequence > 0
        {
            let should_seed = match data.sequence_for_channel(channel, channel) {
                None => true,
                Some(existing) => seq.last_sequence > existing.last_sequence,
            };
            if should_seed
                && data.record_channel_sequence(channel, channel, seq.to_sequence_state())
            {
                dirty = true;
            }
        }
        dirty
    })?;
    Ok(())
}

/// Opens Sciget's durable [`FileUpdateStore`] inside `updates_dir` and seeds it from any
/// legacy per-channel sequence watermarks (`update_sequence_v1`, `update_sequence_beta_v1`).
///
/// Fails closed whenever `prefs_persistent` is `false`, `updates_dir` is unavailable or not a
/// private regular directory, or reading/writing `updater-store.json` fails.
pub fn open_persistent_update_store(
    prefs_persistent: bool,
    updates_dir: Option<&Path>,
    legacy_sequences: &[PersistedUpdateSequence],
) -> Result<Arc<FileUpdateStore>, UpdateCheckError> {
    if !prefs_persistent {
        return Err(UpdateCheckError::Io(
            "durable update sequence storage unavailable (memory-only prefs)".into(),
        ));
    }
    let dir = match updates_dir {
        Some(p) => p.to_path_buf(),
        None => private_update_download_dir()?,
    };
    ensure_private_dir_strict(&dir)?;
    let store = Arc::new(FileUpdateStore::new(dir.join("updater-store.json")));
    // Verify store readability/writability and seed rollback watermarks for every channel.
    let _ = store
        .load()
        .map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    for ch in UpdateChannel::ALL {
        let matching = legacy_sequences.iter().find(|s| s.channel == ch.as_str());
        seed_update_store_sequence(store.as_ref(), matching, ch.as_str())
            .map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    }
    Ok(store)
}

fn ensure_private_dir_strict(dir: &Path) -> Result<(), UpdateCheckError> {
    fs::create_dir_all(dir).map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    let meta = fs::symlink_metadata(dir).map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(UpdateCheckError::Io(format!(
            "refusing non-directory or symlink update path {}",
            dir.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    }
    Ok(())
}

/// Host hooks wiring `rune-update` into Sciget's redacted [`RotatingLogWriter`], sidecar teardown
/// before apply handoff, and pinned external URL preflight.
pub struct ScigetUpdateHooks {
    log_writer: Option<RotatingLogWriter>,
    before_handoff: Option<Arc<dyn Fn(HandoffKind) + Send + Sync>>,
}

impl fmt::Debug for ScigetUpdateHooks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScigetUpdateHooks")
            .field("has_log_writer", &self.log_writer.is_some())
            .field("has_before_handoff", &self.before_handoff.is_some())
            .finish()
    }
}

impl ScigetUpdateHooks {
    pub fn new(
        log_writer: Option<RotatingLogWriter>,
        before_handoff: Option<Arc<dyn Fn(HandoffKind) + Send + Sync>>,
    ) -> Self {
        Self {
            log_writer,
            before_handoff,
        }
    }
}

impl UpdateHooks for ScigetUpdateHooks {
    fn holds_profile(&self) -> ProfileLease {
        ProfileLease::Held
    }

    fn on_before_handoff(&self, kind: HandoffKind) {
        if let Some(ref cb) = self.before_handoff {
            cb(kind);
        }
        if let Some(ref writer) = self.log_writer {
            writer.write_line(&format!("updater: handoff starting ({kind:?})"));
            writer.flush();
        }
    }

    fn preflight_external_url(&self, url: &str) -> Result<(), String> {
        if is_allowed_external_release_url(url) {
            Ok(())
        } else {
            Err(format!("refusing unpinned external update URL: {url}"))
        }
    }

    fn open_external_url(&self, _url: &str) -> Result<ExternalOpen, String> {
        Ok(ExternalOpen::UseSystemDefault)
    }

    fn on_log(&self, is_error: bool, msg: &str) {
        let scrubbed = redact_secrets(msg);
        if is_error {
            log::warn!("updater: {scrubbed}");
        } else {
            log::info!("updater: {scrubbed}");
        }
        if let Some(ref writer) = self.log_writer {
            let prefix = if is_error { "updater[error]" } else { "updater" };
            writer.write_line(&format!("{prefix}: {scrubbed}"));
        }
    }
}

/// Builds Sciget's compiled-in [`UpdaterConfig`] with explicit `app_slug = "sciget-app-v2"`,
/// `bundle_id = "org.sciget.desktop"`, Ed25519 required trust policy, and monotonic sequences.
pub fn build_updater_config(
    current_version: &str,
    updates_dir: PathBuf,
    trusted_pubkeys_b64: &[&str],
    feed_channel: UpdateChannel,
    auto_check: bool,
) -> Result<UpdaterConfig, UpdateCheckError> {
    let pubkeys = decode_ed25519_public_keys(trusted_pubkeys_b64)?;
    let build_channel = BuildChannel::parse(build_channel_label(current_version));

    let mac_team = COMPILED_APPLE_TEAM_ID
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|team| MacTeamPolicy::TeamId(team.to_owned()))
        .unwrap_or(MacTeamPolicy::Disabled);

    let windows_publisher = COMPILED_WINDOWS_PUBLISHER
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|cn| WindowsPublisherPolicy::AnyOf(vec![cn.to_owned()]))
        .unwrap_or(WindowsPublisherPolicy::Disabled);

    let mut cfg = UpdaterConfig::new("Sciget", current_version)
        .with_channels(build_channel, feed_channel.as_str())
        .with_updates_dir(updates_dir)
        .with_user_agent(format!("{UPDATE_APP_ID}/{current_version}"))
        .with_manifest_timeout(Duration::from_secs(15))
        .with_download_timeout(Duration::from_secs(600))
        .with_trust(TrustPolicy {
            ed25519_public_keys: pubkeys,
            signature_mode: SignatureMode::Required,
            enforce_monotonic_sequence: true,
            mac_team,
            windows_publisher,
        });

    // Override `UpdaterConfig::new` defaults explicitly (`sciget` / `app.sciget` -> Sciget identity).
    cfg.app_slug = UPDATE_APP_ID.to_owned();
    cfg.bundle_id = APP_BUNDLE_ID.to_owned();
    cfg.gui_exe_names = vec!["sciget-app-v2".to_owned(), "sciget-app-v2.exe".to_owned()];
    cfg.excluded_sibling_binaries = vec!["NeurodeskAppX".to_owned(), "NeurodeskAppX.exe".to_owned()];
    #[cfg(target_os = "linux")]
    {
        cfg.extra_warm_binaries = vec![LINUX_BUNDLED_NDAPPX_REL.to_owned()];
    }
    cfg.prewarm = true;
    cfg.initial_delay = Duration::from_secs(15);
    cfg.check_interval = Duration::from_secs(3600);
    cfg.auto_check = auto_check;
    cfg.auto_install_on_ready = false;
    cfg.install_on_quit = false;

    cfg.validate()
        .map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;
    Ok(cfg)
}

/// Builds Sciget's compiled-in [`rune_update::win_install::ProductSpec`] used for Windows
/// `InstallLocation` ownership checks and Apps & features metadata reconciliation.
pub fn build_windows_product_spec(current_version: &str) -> rune_update::win_install::ProductSpec {
    rune_update::win_install::ProductSpec::new(
        "Sciget",
        APP_BUNDLE_ID,
        "sciget-app-v2.exe",
        current_version,
    )
    .with_folder("Sciget")
    .with_scheme("sciget")
    .with_publisher("SciGet")
    .with_homepage("https://github.com/scigetorg/sciget-app-v2")
    .with_app_artifact(UPDATE_APP_ID, UPDATE_ARTIFACT_ID)
    .with_channels(build_channel_label(current_version), UPDATE_CHANNEL)
    .with_allowed_existing_exes(vec![
        "NeurodeskAppX.exe".to_owned(),
        "Uninstall.exe".to_owned(),
    ])
}

/// Builds Sciget's compiled-in macOS [`rune_update::macos::MacUpdateConfig`] preserving full
/// SemVer prereleases via `ScigetFullVersion`.
#[cfg(target_os = "macos")]
pub fn build_macos_update_config() -> rune_update::macos::MacUpdateConfig {
    rune_update::macos::MacUpdateConfig {
        version_key: MACOS_VERSION_KEY.to_owned(),
        preferred_targets: vec![current_target_key().to_owned()],
        ..Default::default()
    }
}

/// Builds Sciget's compiled-in macOS [`rune_update::macos::SupervisorOptions`].
#[cfg(target_os = "macos")]
pub fn build_macos_supervisor_options() -> rune_update::macos::SupervisorOptions {
    rune_update::macos::SupervisorOptions {
        gui_exe_names: vec!["sciget-app-v2".to_owned()],
        excluded_sibling_binaries: vec!["NeurodeskAppX".to_owned()],
        ..Default::default()
    }
}

/// Builds Sciget's compiled-in Linux [`rune_update::linux::LinuxUpdateConfig`].
#[cfg(target_os = "linux")]
pub fn build_linux_update_config(current_version: &str) -> rune_update::linux::LinuxUpdateConfig {
    let mut updater = UpdaterConfig::new("Sciget", current_version)
        .with_channels(
            BuildChannel::parse(build_channel_label(current_version)),
            UPDATE_CHANNEL,
        );
    updater.app_slug = UPDATE_APP_ID.to_owned();
    updater.bundle_id = APP_BUNDLE_ID.to_owned();
    updater.gui_exe_names = vec!["sciget-app-v2".to_owned()];
    updater.excluded_sibling_binaries = vec!["NeurodeskAppX".to_owned()];
    updater.extra_warm_binaries = vec![LINUX_BUNDLED_NDAPPX_REL.to_owned()];
    if let Some(dir) = private_app_data_dir().map(|d| d.join("updates")) {
        updater.updates_dir = Some(dir);
    }

    rune_update::linux::LinuxUpdateConfig::from_updater(&updater)
        .with_package_name(UPDATE_APP_ID)
        .with_wm_class(APP_BUNDLE_ID)
        .with_url_scheme("sciget")
        .with_stage_root_prefix(UPDATE_APP_ID)
        .with_version_banner_prefix(UPDATE_APP_ID)
        .with_appimage_inner_bin(Some(UPDATE_APP_ID.to_owned()))
}

/// Builds Sciget's compiled-in [`ApplyHostConfig`] for `rune_update::apply::run_if_asked_with`
/// across macOS, Windows, and Linux so process environment variables cannot steer the
/// `--apply-update` helper.
pub fn build_apply_host_config(
    current_version: &'static str,
) -> ApplyHostConfig<impl FnOnce() -> Option<PathBuf>> {
    let cfg = ApplyHostConfig::new(private_app_data_dir);
    #[cfg(target_os = "linux")]
    let cfg = cfg.with_linux(move || build_linux_update_config(current_version));
    #[cfg(target_os = "macos")]
    let cfg = cfg.with_macos(build_macos_supervisor_options);
    #[cfg(windows)]
    let cfg = cfg.with_windows(move || build_windows_supervisor_config(current_version));
    #[cfg(not(any(target_os = "linux", windows)))]
    let _ = current_version;
    cfg
}

/// Copies regular non-symlink NSIS install artifacts (`Uninstall.exe`, `sciget.ico`) from
/// `source_dir` into `dest_dir` when absent in `dest_dir`, writing atomically via a temp sibling.
///
/// Used both before Windows swap handoff (`root` -> `staged_dir`) and as a post-publish
/// reconciliation step (`old_dir` -> `root`) so NSIS uninstallation and Start menu icons survive
/// transactional directory replacement intact.
pub fn carry_windows_nsis_files(source_dir: &Path, dest_dir: &Path) -> Result<Vec<String>, String> {
    let mut carried = Vec::new();
    for &filename in WINDOWS_NSIS_PRESERVE_FILES {
        let src = source_dir.join(filename);
        let Ok(src_meta) = fs::symlink_metadata(&src) else {
            continue;
        };
        if src_meta.file_type().is_symlink() || !src_meta.is_file() {
            continue;
        }
        let dst = dest_dir.join(filename);
        if fs::symlink_metadata(&dst).is_ok() {
            continue;
        }
        let tmp = dest_dir.join(format!(".{filename}.carry-{}", std::process::id()));
        if let Err(err) = fs::copy(&src, &tmp) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("could not preserve {filename}: {err}"));
        }
        if let Err(err) = fs::rename(&tmp, &dst) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("could not place preserved {filename}: {err}"));
        }
        carried.push(filename.to_owned());
    }
    Ok(carried)
}

#[cfg(windows)]
fn build_windows_supervisor_config(
    current_version: &'static str,
) -> rune_update::windows::supervisor::SupervisorConfig {
    rune_update::windows::supervisor::SupervisorConfig {
        product: Some(build_windows_product_spec(current_version)),
        on_post_publish_refresh: Some(Arc::new(move |root: &Path| {
            reconcile_windows_post_publish(root, current_version)
        })),
        ..Default::default()
    }
}

/// Reconciles NSIS `Uninstall.exe`/`sciget.ico` from `.{root}.old-<pid>` (if absent after swap)
/// and updates `DisplayVersion` under `HKCU\...\Uninstall\org.sciget.desktop` without overwriting
/// NSIS's `UninstallString` or `DisplayIcon`.
#[cfg(windows)]
fn reconcile_windows_post_publish(root: &Path, new_version: &str) -> Result<bool, String> {
    let old_dir = rune_update::windows::beside(root, &format!("old-{}", std::process::id()));
    if old_dir.is_dir() {
        let _ = carry_windows_nsis_files(&old_dir, root)?;
    }

    let spec = build_windows_product_spec(new_version);
    if !rune_update::win_install::installed_root(&spec)
        .is_some_and(|registered| rune_update::win_install::same_path(&registered, root))
    {
        return Ok(false);
    }

    let subkey = format!(
        r"{}\{}",
        rune_update::win_install::UNINSTALL_KEY,
        APP_BUNDLE_ID
    );
    let key = rune_core::win_reg::CURRENT_USER
        .open_rw(&subkey)
        .or_else(|_| rune_core::win_reg::CURRENT_USER.create(&subkey))
        .map_err(|e| format!("open HKCU uninstall entry: {e}"))?;
    key.set_string("DisplayVersion", new_version)
        .map_err(|e| format!("update HKCU DisplayVersion: {e}"))?;
    Ok(true)
}

/// Classifies the running installation's update delivery capability.
pub fn detect_install_delivery_mode(exe: &Path, current_version: &str) -> InstallDeliveryMode {
    #[cfg(target_os = "linux")]
    {
        let linux_cfg = build_linux_update_config(current_version);
        detect_linux_delivery_mode(exe, &linux_cfg)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = current_version;
        detect_macos_delivery_mode(exe)
    }
    #[cfg(windows)]
    {
        detect_windows_delivery_mode(exe, current_version)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (exe, current_version);
        InstallDeliveryMode::ManualDownload {
            reason: "In-place self-update is not supported on this platform.".into(),
        }
    }
}

/// Classifies a Linux executable path using `rune_update::linux::detect_install` while preserving
/// package-manager and manual download fallbacks for `.deb`, `.rpm`, Flatpak, Snap, Nix,
/// AppImage, and unmanaged tarball extracts.
#[cfg(target_os = "linux")]
pub fn detect_linux_delivery_mode(
    exe: &Path,
    linux_cfg: &rune_update::linux::LinuxUpdateConfig,
) -> InstallDeliveryMode {
    use rune_update::linux::InstallKind as LinuxInstall;

    if std::env::var_os("SNAP").is_some() {
        return InstallDeliveryMode::PackageManaged { manager: "Snap" };
    }
    if std::env::var_os("FLATPAK_ID").is_some() || Path::new("/.flatpak-info").exists() {
        return InstallDeliveryMode::PackageManaged { manager: "Flatpak" };
    }
    if exe.starts_with("/nix/store")
        || exe
            .canonicalize()
            .is_ok_and(|canon| canon.starts_with("/nix/store"))
    {
        return InstallDeliveryMode::PackageManaged { manager: "Nix" };
    }

    match rune_update::linux::detect_install(exe, linux_cfg) {
        Some(LinuxInstall::UnpackedInPlace { .. }) => InstallDeliveryMode::InPlaceManaged,
        Some(LinuxInstall::Deb) => InstallDeliveryMode::PackageManaged { manager: "apt" },
        Some(LinuxInstall::Rpm) => InstallDeliveryMode::PackageManaged { manager: "dnf" },
        Some(LinuxInstall::AppImageInPlace { .. } | LinuxInstall::AppImageExternal) => {
            InstallDeliveryMode::ManualDownload {
                reason: "AppImage builds update via manual download from GitHub Releases.".into(),
            }
        }
        None => {
            if linux_install_kind_for_exe(exe) == LinuxInstallKind::SystemPackage {
                InstallDeliveryMode::PackageManaged { manager: "apt/dnf" }
            } else {
                InstallDeliveryMode::ManualDownload {
                    reason: "Unmanaged Linux binary — install via `sciget-app-v2 --install-linux` for in-place updates, or download verified archives manually.".into(),
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_delivery_mode(exe: &Path) -> InstallDeliveryMode {
    let Ok(exe_canon) = exe.canonicalize() else {
        return InstallDeliveryMode::ManualDownload {
            reason: "Unable to resolve running executable path — download verified updates manually.".into(),
        };
    };
    let Some(app) = rune_update::macos::bundle_root_from_exe(&exe_canon) else {
        return InstallDeliveryMode::ManualDownload {
            reason: "Running outside Sciget.app — download verified updates manually.".into(),
        };
    };
    let Ok(info) = rune_update::macos::bundle_info_with_key(&app, MACOS_VERSION_KEY) else {
        return InstallDeliveryMode::ManualDownload {
            reason: "Bundle Info.plist is missing ScigetFullVersion — download verified updates manually.".into(),
        };
    };
    if info.id != APP_BUNDLE_ID {
        return InstallDeliveryMode::ManualDownload {
            reason: format!(
                "Unexpected bundle ID '{}' — download verified updates manually.",
                info.id
            ),
        };
    }
    if rune_update::macos::updates_disabled_by_policy(&info.id) {
        return InstallDeliveryMode::ManualDownload {
            reason: "In-place updates are disabled by macOS enterprise policy.".into(),
        };
    }
    if info.team.is_none() {
        return InstallDeliveryMode::ManualDownload {
            reason: "Unsigned or development macOS build — in-place self-update requires a signed Sciget.app bundle.".into(),
        };
    }
    if let Err(why) = rune_update::macos::bundle::check_replaceable(&app, "Sciget") {
        return InstallDeliveryMode::ManualDownload { reason: why };
    }
    InstallDeliveryMode::InPlaceManaged
}

#[cfg(windows)]
fn detect_windows_delivery_mode(exe: &Path, current_version: &str) -> InstallDeliveryMode {
    let Some(root) = exe.parent() else {
        return InstallDeliveryMode::ManualDownload {
            reason: "Unable to locate Windows install folder — download verified updates manually.".into(),
        };
    };
    let spec = build_windows_product_spec(current_version);
    let owned_by_receipt = rune_update::win_install::has_receipt(&spec, root);
    let owned_by_uninstall = rune_update::win_install::installed_root(&spec)
        .is_some_and(|registered| rune_update::win_install::same_path(&registered, root));
    if !owned_by_receipt && !owned_by_uninstall {
        return InstallDeliveryMode::ManualDownload {
            reason: "Portable Windows build — install with Sciget Setup to enable in-place self-updates, or download verified updates manually.".into(),
        };
    }
    InstallDeliveryMode::InPlaceManaged
}

/// Wrapper around [`rune_update::windows::WindowsPlatform`] that preserves NSIS `Uninstall.exe`
/// and `sciget.ico` into `staged_dir` before spawning `--apply-update`.
#[cfg(windows)]
struct WindowsPreservingPlatform {
    inner: Arc<rune_update::windows::WindowsPlatform>,
}

#[cfg(windows)]
impl WindowsPreservingPlatform {
    fn preserve_nsis_into_staged(&self) -> Result<(), String> {
        if let Some(staged_dir) = self.inner.staged_dir() {
            carry_windows_nsis_files(self.inner.root(), &staged_dir)?;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Platform for WindowsPreservingPlatform {
    fn version(&self) -> &str {
        self.inner.version()
    }
    fn check(&self) -> Result<Option<Target>, String> {
        self.inner.check()
    }
    fn stage(&self, report: Report<'_>) -> Result<(), String> {
        self.inner.stage(report)
    }
    fn install(&self) -> Result<(), String> {
        self.preserve_nsis_into_staged()?;
        self.inner.install()
    }
    fn relaunches(&self) -> bool {
        self.inner.relaunches()
    }
    fn supports_install_on_quit(&self) -> bool {
        self.inner.supports_install_on_quit()
    }
    fn installs_on_quit(&self) -> bool {
        self.inner.installs_on_quit()
    }
    fn install_on_quit(&self) {
        let _ = self.preserve_nsis_into_staged();
        self.inner.install_on_quit();
    }
    fn auto_install(&self) -> bool {
        self.inner.auto_install()
    }
    fn external(&self) -> bool {
        self.inner.external()
    }
    fn external_install(&self, url: &str) -> Result<(), String> {
        self.inner.external_install(url)
    }
    fn external_install_system(&self, url: &str) -> Result<(), String> {
        self.inner.external_install_system(url)
    }
    fn fallback_download_url(&self) -> Option<String> {
        self.inner.fallback_download_url()
    }
    fn has_staged(&self) -> bool {
        self.inner.has_staged()
    }
    fn take_last_error(&self) -> Option<String> {
        self.inner.take_last_error()
    }
    fn peek_last_apply_failure(&self) -> Option<rune_update::platform::LastApplyFailure> {
        self.inner.peek_last_apply_failure()
    }
    fn clear_last_apply_failure(&self) {
        self.inner.clear_last_apply_failure();
    }
    fn take_last_apply_failure(&self) -> Option<rune_update::platform::LastApplyFailure> {
        self.inner.take_last_apply_failure()
    }
    fn pending_version_digest(&self) -> Option<(String, Option<String>)> {
        self.inner.pending_version_digest()
    }
    fn staged_digest(&self) -> Option<String> {
        self.inner.staged_digest()
    }
    fn is_install_intact(&self) -> bool {
        self.inner.is_install_intact()
    }
    fn stage_allows_external_fallback(&self) -> bool {
        self.inner.stage_allows_external_fallback()
    }
    fn cancel_in_flight(&self) {
        self.inner.cancel_in_flight();
    }
    fn resolve_feed_channel(
        &self,
        channel: &str,
        switch: ChannelSwitch,
        feed: Option<&Arc<dyn Feed>>,
    ) -> Option<Result<Arc<dyn Feed>, String>> {
        self.inner.resolve_feed_channel(channel, switch, feed)
    }
    fn set_feed_channel(
        &self,
        channel: &str,
        switch: ChannelSwitch,
        feed: Option<Arc<dyn Feed>>,
    ) -> Result<(), String> {
        self.inner.set_feed_channel(channel, switch, feed)
    }
}

/// [`Platform`] fallback sharing the exact same [`UpdateEngine`] (Ed25519 trust + pinned URLs +
/// monotonic sequence persistence) for installations where in-place replacement is unsupported
/// (unsigned macOS, portable Windows, Linux `.deb`/`.rpm`/Flatpak/Snap/AppImage/unmanaged).
pub struct ManualFallbackPlatform {
    engine: Arc<UpdateEngine>,
    hooks: Arc<dyn UpdateHooks>,
    manual_offer: SharedManualOffer,
    target_platform: TargetPlatform,
    preferred_targets: Vec<String>,
}

impl fmt::Debug for ManualFallbackPlatform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ManualFallbackPlatform")
            .field("preferred_targets", &self.preferred_targets)
            .finish_non_exhaustive()
    }
}

impl ManualFallbackPlatform {
    pub fn new(
        engine: Arc<UpdateEngine>,
        hooks: Arc<dyn UpdateHooks>,
        manual_offer: SharedManualOffer,
    ) -> Self {
        let os = TargetOs::current().unwrap_or(TargetOs::Linux);
        let arch = TargetArch::current().unwrap_or(TargetArch::X86_64);
        let install = match os {
            TargetOs::Macos => InstallKind::MacosApp,
            TargetOs::Windows => InstallKind::WindowsBundle,
            TargetOs::Linux => InstallKind::Linux(LinuxPkgKind::Unknown),
        };
        let base_key = current_target_key().to_owned();
        // On Linux, prefer `linux-<arch>-zst` (falling back to legacy `linux-<arch>`) so
        // unmanaged and managed (`--install-linux`) installs record the exact same target digest
        // for a given manifest sequence and switching to `--install-linux` never triggers false
        // equivocation rejections on the same sequence.
        let preferred_targets = if os == TargetOs::Linux {
            vec![format!("{base_key}-zst"), base_key]
        } else {
            vec![base_key]
        };
        Self {
            engine,
            hooks,
            manual_offer,
            target_platform: TargetPlatform { os, arch, install },
            preferred_targets,
        }
    }
}

impl Platform for ManualFallbackPlatform {
    fn version(&self) -> &str {
        &self.engine.config().current_version
    }

    fn check(&self) -> Result<Option<Target>, String> {
        let target_refs: Vec<&str> = self.preferred_targets.iter().map(String::as_str).collect();
        let outcome = self
            .engine
            .check_feed(self.target_platform, &target_refs)
            .map_err(|e| e.to_string())?;
        match outcome {
            FeedOutcome::Available(cand) => {
                let version = cand.offer.version.clone();
                let release_page_url = format!("{RELEASE_TAG_BASE_URL}v{version}");
                if let Some(ref payload) = cand.offer.payload
                    && let Ok(mut slot) = self.manual_offer.lock()
                {
                    let channel = if cand.channel == "beta" {
                        UpdateChannel::Beta
                    } else {
                        UpdateChannel::Stable
                    };
                    *slot = Some(ManualUpdateOffer {
                        channel,
                        version: version.clone(),
                        sequence: cand.offer.sequence.unwrap_or(0),
                        release_page_url: release_page_url.clone(),
                        download_url: payload.url.clone(),
                        sha256_hex: payload.checksum.to_hex(),
                        size: payload.size,
                    });
                }
                Ok(Some(Target::External {
                    version,
                    url: release_page_url,
                }))
            }
            FeedOutcome::UpToDate | FeedOutcome::NotModified => {
                if let Ok(mut slot) = self.manual_offer.lock() {
                    *slot = None;
                }
                Ok(None)
            }
            FeedOutcome::RolloutDeferred { .. } => Ok(None),
            FeedOutcome::NoTarget => Err(format!(
                "no release target entry found for platform '{}'",
                self.preferred_targets.join(", ")
            )),
        }
    }

    fn stage(&self, _report: Report<'_>) -> Result<(), String> {
        Err("In-place staging is not enabled for this installation; use manual download.".into())
    }

    fn install(&self) -> Result<(), String> {
        Err("In-place apply is not enabled for this installation; use manual download.".into())
    }

    fn external(&self) -> bool {
        true
    }

    fn external_install(&self, url: &str) -> Result<(), String> {
        rune_update::platform::open_external_with_hooks(url, self.hooks.as_ref(), open_url_system)
    }

    fn external_install_system(&self, url: &str) -> Result<(), String> {
        open_url_system(url)
    }

    fn has_staged(&self) -> bool {
        false
    }

    fn cancel_in_flight(&self) {
        self.engine.cancel_in_flight();
    }

    fn resolve_feed_channel(
        &self,
        channel: &str,
        switch: ChannelSwitch,
        feed: Option<&Arc<dyn Feed>>,
    ) -> Option<Result<Arc<dyn Feed>, String>> {
        Some(
            self.engine
                .resolve_feed_channel(channel, switch, feed)
                .map_err(|e| e.to_string()),
        )
    }

    fn set_feed_channel(
        &self,
        channel: &str,
        switch: ChannelSwitch,
        feed: Option<Arc<dyn Feed>>,
    ) -> Result<(), String> {
        self.engine
            .set_feed_channel(channel, switch, feed)
            .map_err(|e| e.to_string())?;
        if let Ok(mut slot) = self.manual_offer.lock() {
            *slot = None;
        }
        Ok(())
    }
}

fn open_url_system(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/open")
            .arg(url)
            .status()
            .map_err(|e| format!("Could not open URL: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("open exited with {status}"))
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let rundll32 = std::env::var_os("SystemRoot")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32")
            .join("rundll32.exe");
        let status = std::process::Command::new(rundll32)
            .arg("url.dll,FileProtocolHandler")
            .arg(url)
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("Could not open URL: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("rundll32 exited with {status}"))
        }
    }
    #[cfg(target_os = "linux")]
    {
        rune_update::linux::detect::open_external_url_system(url)
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = url;
        Err("Opening external URLs is unsupported on this target".into())
    }
}

/// Decorator around any in-place [`Platform`] backend that:
/// 1. Records the latest Ed25519-verified candidate version returned by [`Platform::check`] into
///    [`SharedVerifiedVersion`], and
/// 2. Supplies a pinned GitHub Release page fallback URL when the inner platform returns `None`
///    from [`Platform::fallback_download_url`], so repeatable non-security staging failures
///    degrade cleanly to a manual download link instead of a dead-end error.
struct FallbackAwarePlatform {
    inner: Arc<dyn Platform>,
    verified_version: SharedVerifiedVersion,
    stage_denied_fallback: SharedStageDeniedFallback,
}

impl FallbackAwarePlatform {
    fn new(
        inner: Arc<dyn Platform>,
        verified_version: SharedVerifiedVersion,
        stage_denied_fallback: SharedStageDeniedFallback,
    ) -> Self {
        Self {
            inner,
            verified_version,
            stage_denied_fallback,
        }
    }

    fn pinned_release_fallback_url(&self) -> Option<String> {
        let ver = self.verified_version.lock().ok().and_then(|g| g.clone())?;
        semver::Version::parse(&ver)
            .ok()
            .map(|_| format!("{RELEASE_TAG_BASE_URL}v{ver}"))
    }
}

impl Platform for FallbackAwarePlatform {
    fn version(&self) -> &str {
        self.inner.version()
    }
    fn check(&self) -> Result<Option<Target>, String> {
        self.stage_denied_fallback.store(false, Ordering::Release);
        let res = self.inner.check()?;
        if let Ok(mut slot) = self.verified_version.lock() {
            match &res {
                Some(Target::Restart(v))
                | Some(Target::Installed(v))
                | Some(Target::External { version: v, .. }) => {
                    *slot = Some(v.clone());
                }
                None => {
                    *slot = None;
                }
            }
        }
        Ok(res)
    }
    fn stage(&self, report: Report<'_>) -> Result<(), String> {
        self.stage_denied_fallback.store(false, Ordering::Release);
        let res = self.inner.stage(report);
        if res.is_err() && !self.inner.stage_allows_external_fallback() {
            self.stage_denied_fallback.store(true, Ordering::Release);
        }
        res
    }
    fn install(&self) -> Result<(), String> {
        self.inner.install()
    }
    fn relaunches(&self) -> bool {
        self.inner.relaunches()
    }
    fn supports_install_on_quit(&self) -> bool {
        self.inner.supports_install_on_quit()
    }
    fn installs_on_quit(&self) -> bool {
        self.inner.installs_on_quit()
    }
    fn install_on_quit(&self) {
        self.inner.install_on_quit();
    }
    fn auto_install(&self) -> bool {
        self.inner.auto_install()
    }
    fn external(&self) -> bool {
        self.inner.external()
    }
    fn external_install(&self, url: &str) -> Result<(), String> {
        self.inner.external_install(url)
    }
    fn external_install_system(&self, url: &str) -> Result<(), String> {
        self.inner.external_install_system(url)
    }
    fn fallback_download_url(&self) -> Option<String> {
        self.inner
            .fallback_download_url()
            .filter(|u| !u.trim().is_empty())
            .or_else(|| self.pinned_release_fallback_url())
    }
    fn has_staged(&self) -> bool {
        self.inner.has_staged()
    }
    fn take_last_error(&self) -> Option<String> {
        self.inner.take_last_error()
    }
    fn peek_last_apply_failure(&self) -> Option<rune_update::platform::LastApplyFailure> {
        self.inner.peek_last_apply_failure()
    }
    fn clear_last_apply_failure(&self) {
        self.inner.clear_last_apply_failure();
    }
    fn take_last_apply_failure(&self) -> Option<rune_update::platform::LastApplyFailure> {
        self.inner.take_last_apply_failure()
    }
    fn pending_version_digest(&self) -> Option<(String, Option<String>)> {
        self.inner.pending_version_digest()
    }
    fn staged_digest(&self) -> Option<String> {
        self.inner.staged_digest()
    }
    fn is_install_intact(&self) -> bool {
        self.inner.is_install_intact()
    }
    fn stage_allows_external_fallback(&self) -> bool {
        self.inner.stage_allows_external_fallback()
    }
    fn cancel_in_flight(&self) {
        self.inner.cancel_in_flight();
    }
    fn resolve_feed_channel(
        &self,
        channel: &str,
        switch: ChannelSwitch,
        feed: Option<&Arc<dyn Feed>>,
    ) -> Option<Result<Arc<dyn Feed>, String>> {
        self.inner.resolve_feed_channel(channel, switch, feed)
    }
    fn set_feed_channel(
        &self,
        channel: &str,
        switch: ChannelSwitch,
        feed: Option<Arc<dyn Feed>>,
    ) -> Result<(), String> {
        self.inner.set_feed_channel(channel, switch, feed)?;
        self.stage_denied_fallback.store(false, Ordering::Release);
        if let Ok(mut slot) = self.verified_version.lock() {
            *slot = None;
        }
        Ok(())
    }
}

/// Builds the active `rune-update` [`Platform`] backend for `exe` alongside its classified
/// [`InstallDeliveryMode`], always wiring our pinned [`PinnedFeed`], [`UreqUpdateTransport`],
/// durable [`UpdateStore`], and redacted [`UpdateHooks`].
#[allow(clippy::too_many_arguments)]
pub fn build_platform_backend(
    exe: &Path,
    config: UpdaterConfig,
    feed: Arc<dyn Feed>,
    transport: Arc<dyn Transport>,
    store: Arc<dyn UpdateStore>,
    hooks: Arc<dyn UpdateHooks>,
    manual_offer: SharedManualOffer,
    verified_version: SharedVerifiedVersion,
    stage_denied_fallback: SharedStageDeniedFallback,
) -> (InstallDeliveryMode, Arc<dyn Platform>) {
    let mode = detect_install_delivery_mode(exe, &config.current_version);
    if mode != InstallDeliveryMode::InPlaceManaged {
        let engine = Arc::new(UpdateEngine::new(config, feed, transport, store));
        let fallback = Arc::new(ManualFallbackPlatform::new(engine, hooks, manual_offer));
        return (mode, fallback);
    }

    #[cfg(target_os = "macos")]
    {
        let mut mac_updater_cfg = config.clone();
        if matches!(mac_updater_cfg.trust.mac_team, MacTeamPolicy::Disabled)
            && let Ok(exe_canon) = exe.canonicalize()
            && let Some(app) = rune_update::macos::bundle_root_from_exe(&exe_canon)
            && let Ok(info) = rune_update::macos::bundle_info_with_key(&app, MACOS_VERSION_KEY)
            && let Some(team) = info.team
        {
            mac_updater_cfg.trust.mac_team = MacTeamPolicy::TeamId(team);
        }
        let mac_cfg = build_macos_update_config();
        let engine = Arc::new(UpdateEngine::new(
            mac_updater_cfg.clone(),
            Arc::clone(&feed),
            Arc::clone(&transport),
            Arc::clone(&store),
        ));
        if let Some(mac_platform) = rune_update::macos::MacPlatform::with_engine(
            exe,
            mac_updater_cfg,
            mac_cfg,
            engine,
            Arc::clone(&hooks),
        ) {
            return (
                InstallDeliveryMode::InPlaceManaged,
                Arc::new(FallbackAwarePlatform::new(
                    Arc::new(mac_platform),
                    verified_version,
                    stage_denied_fallback,
                )),
            );
        }
        let fallback_engine = Arc::new(UpdateEngine::new(config, feed, transport, store));
        (
            InstallDeliveryMode::ManualDownload {
                reason: "macOS bundle is not eligible for in-place replacement; using verified manual download.".into(),
            },
            Arc::new(ManualFallbackPlatform::new(
                fallback_engine,
                hooks,
                manual_offer,
            )),
        )
    }

    #[cfg(windows)]
    {
        let opts = rune_update::windows::WindowsOptions {
            product: Some(build_windows_product_spec(&config.current_version)),
            preferred_targets: vec![current_target_key().to_owned()],
            external_installer_url: None,
            ..Default::default()
        };
        if let Some(win_platform) = rune_update::windows::WindowsPlatform::build(
            exe,
            config.clone(),
            Arc::clone(&feed),
            Arc::clone(&transport),
            Some(Arc::clone(&store)),
            Some(Arc::clone(&hooks)),
            opts,
        ) {
            return (
                InstallDeliveryMode::InPlaceManaged,
                Arc::new(FallbackAwarePlatform::new(
                    Arc::new(WindowsPreservingPlatform {
                        inner: win_platform,
                    }),
                    verified_version,
                    stage_denied_fallback,
                )),
            );
        }
        let fallback_engine = Arc::new(UpdateEngine::new(config, feed, transport, store));
        (
            InstallDeliveryMode::ManualDownload {
                reason: "Windows installation could not enable in-place replacement; using verified manual download.".into(),
            },
            Arc::new(ManualFallbackPlatform::new(
                fallback_engine,
                hooks,
                manual_offer,
            )),
        )
    }

    #[cfg(target_os = "linux")]
    {
        let mut linux_cfg = build_linux_update_config(&config.current_version);
        linux_cfg.updater = config.clone();
        let engine = Arc::new(UpdateEngine::new(
            config.clone(),
            Arc::clone(&feed),
            Arc::clone(&transport),
            Arc::clone(&store),
        ));
        if let Some(linux_platform) =
            rune_update::linux::Linux::with_engine(exe, linux_cfg, engine, Arc::clone(&hooks))
        {
            return (
                InstallDeliveryMode::InPlaceManaged,
                Arc::new(FallbackAwarePlatform::new(
                    Arc::new(linux_platform),
                    verified_version,
                    stage_denied_fallback,
                )),
            );
        }
        let fallback_engine = Arc::new(UpdateEngine::new(config, feed, transport, store));
        (
            InstallDeliveryMode::ManualDownload {
                reason: "Linux installation could not enable in-place replacement; using verified manual download.".into(),
            },
            Arc::new(ManualFallbackPlatform::new(
                fallback_engine,
                hooks,
                manual_offer,
            )),
        )
    }

    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        let _ = (verified_version, stage_denied_fallback);
        let engine = Arc::new(UpdateEngine::new(config, feed, transport, store));
        (
            InstallDeliveryMode::ManualDownload {
                reason: "In-place self-update is not supported on this platform.".into(),
            },
            Arc::new(ManualFallbackPlatform::new(engine, hooks, manual_offer)),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    use rune_update::model::{Checksum, DeltaPatch, PatchFormat, Payload, PayloadFormat, UpdateOffer};
    use rune_update::packaging::{
        ManifestBuildInput, TargetArtifactInput, build_and_sign_manifest, generate_keypair,
        sha256_checksum,
    };
    use rune_update::store::MemoryUpdateStore;
    use rune_update::trust::SequenceState;
    use uuid::Uuid;

    use super::*;

    struct StubFeed {
        candidate: FeedCandidate,
        external_url: Option<String>,
    }

    impl Feed for StubFeed {
        fn id(&self) -> &str {
            "stub-feed"
        }

        fn check(&self, _ctx: &CheckCtx<'_>) -> Result<FeedOutcome, UpdateError> {
            Ok(FeedOutcome::Available(Box::new(self.candidate.clone())))
        }

        fn external_artifact_url(&self, _ctx: &CheckCtx<'_>, _target_slug: &str) -> Option<String> {
            self.external_url.clone()
        }
    }

    struct DummyTransport;

    impl Transport for DummyTransport {
        fn get(&self, _req: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::Network("unused".into()))
        }
    }

    fn base_candidate() -> FeedCandidate {
        let sha = sha256_checksum(b"payload-bytes");
        FeedCandidate {
            offer: UpdateOffer {
                version: "0.2.0".into(),
                channel: BuildChannel::Stable,
                sequence: Some(10),
                notes: Some("Untrusted unsigned note".into()),
                delivery: DeliveryMode::InAppRestart,
                payload: Some(Payload {
                    format: PayloadFormat::TarZst,
                    url: "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64-unpacked.tar.zst".into(),
                    size: 13,
                    checksum: sha,
                    signature: None,
                    deltas: Vec::new(),
                }),
            },
            app: UPDATE_APP_ID.into(),
            artifact: UPDATE_ARTIFACT_ID.into(),
            channel: UPDATE_CHANNEL.into(),
            target_key: "linux-x86_64-zst".into(),
            fallback: None,
            fallback_target_key: None,
            alternate_sha256s: Vec::new(),
            required: false,
            rollout_percent: 100,
        }
    }

    fn make_ctx(transport: &dyn Transport) -> CheckCtx<'_> {
        CheckCtx {
            transport,
            platform: TargetPlatform {
                os: TargetOs::Linux,
                arch: TargetArch::X86_64,
                install: InstallKind::Linux(LinuxPkgKind::Unpacked),
            },
            current_version: "0.1.0-alpha.5",
            installed_sha256: None,
            build_channel: BuildChannel::Beta,
            feed_channel: UPDATE_CHANNEL,
            rollout_bucket: 0,
            preferred_targets: &["linux-x86_64-zst"],
            cache: None,
        }
    }

    #[test]
    fn pinned_feed_accepts_valid_github_urls_and_strips_unsigned_notes() {
        let pinned = PinnedFeed::wrap(
            Arc::new(StubFeed {
                candidate: base_candidate(),
                external_url: Some(
                    "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-0.2.0-macos-arm64.dmg".into(),
                ),
            }),
            false,
        );
        let ctx = make_ctx(&DummyTransport);
        let outcome = pinned.check(&ctx).expect("valid pinned URLs pass");
        match outcome {
            FeedOutcome::Available(cand) => {
                assert_eq!(cand.offer.notes, None, "unsigned notes must be stripped");
            }
            other => panic!("expected Available, got {other:?}"),
        }
        assert!(
            pinned.external_artifact_url(&ctx, "macos-arm64-dmg").is_some(),
            "pinned external artifact URL must pass"
        );
    }

    #[test]
    fn pinned_feed_rejects_unpinned_payload_fallback_patch_and_external_urls() {
        let ctx = make_ctx(&DummyTransport);

        // 1. Rogue payload origin
        let mut bad_payload = base_candidate();
        bad_payload.offer.payload.as_mut().unwrap().url =
            "https://evil.example.com/v0.2.0/Sciget.tar.zst".into();
        let err = PinnedFeed::wrap(
            Arc::new(StubFeed {
                candidate: bad_payload,
                external_url: None,
            }),
            false,
        )
        .check(&ctx)
        .expect_err("rogue payload URL must be rejected");
        assert!(matches!(
            err.kind(),
            rune_update::model::UpdateErrorKind::Verification(_)
        ));

        // 2. Tag/version mismatch in payload URL
        let mut wrong_tag = base_candidate();
        wrong_tag.offer.payload.as_mut().unwrap().url =
            "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.1.9/Sciget.tar.zst"
                .into();
        PinnedFeed::wrap(
            Arc::new(StubFeed {
                candidate: wrong_tag,
                external_url: None,
            }),
            false,
        )
        .check(&ctx)
        .expect_err("version-mismatched payload URL must be rejected");

        // 3. Rogue fallback payload URL
        let mut bad_fallback = base_candidate();
        bad_fallback.fallback = Some(Payload {
            format: PayloadFormat::TarZst,
            url: "https://attacker.example/fallback.tar.zst".into(),
            size: 13,
            checksum: sha256_checksum(b"fallback"),
            signature: None,
            deltas: Vec::new(),
        });
        PinnedFeed::wrap(
            Arc::new(StubFeed {
                candidate: bad_fallback,
                external_url: None,
            }),
            false,
        )
        .check(&ctx)
        .expect_err("rogue fallback URL must be rejected");

        // 4. Rogue delta patch URL
        let mut bad_patch = base_candidate();
        bad_patch
            .offer
            .payload
            .as_mut()
            .unwrap()
            .deltas
            .push(DeltaPatch {
                format: PatchFormat::RunePatchV1,
                url: "https://attacker.example/patch.bin".into(),
                size: 10,
                checksum: sha256_checksum(b"patch"),
                from_sha256: "a".repeat(64),
                to_sha256: "b".repeat(64),
                from_version: Some("0.1.0-alpha.5".into()),
                signature: None,
            });
        PinnedFeed::wrap(
            Arc::new(StubFeed {
                candidate: bad_patch,
                external_url: None,
            }),
            false,
        )
        .check(&ctx)
        .expect_err("rogue patch URL must be rejected");

        // 5. Rogue external_artifact_url is filtered out (fail-closed None)
        let bad_ext = PinnedFeed::wrap(
            Arc::new(StubFeed {
                candidate: base_candidate(),
                external_url: Some("https://evil.example.com/Sciget.dmg".into()),
            }),
            false,
        );
        assert_eq!(bad_ext.external_artifact_url(&ctx, "macos-arm64-dmg"), None);
    }

    #[test]
    fn ureq_transport_streams_headers_status_and_rejects_disallowed_urls() {
        let transport = UreqUpdateTransport::new();
        let err = transport
            .get(&HttpRequest {
                url: "http://example.com/latest.json".into(),
                headers: Vec::new(),
                timeout: Some(Duration::from_secs(2)),
            })
            .err()
            .expect("non-loopback HTTP must be rejected by policy");
        assert!(matches!(err, TransportError::Policy(_)));

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 2048];
            let n = stream.read(&mut req_buf).unwrap();
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            assert!(
                req_text.to_ascii_lowercase().contains("x-sciget-test: ok"),
                "expected custom header in request: {req_text}"
            );
            let body = b"hello-from-ureq-transport";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });

        let mut resp = transport
            .get(&HttpRequest {
                url: format!("http://{addr}/latest.json"),
                headers: vec![("X-Sciget-Test".into(), "ok".into())],
                timeout: Some(Duration::from_secs(5)),
            })
            .expect("loopback GET succeeds in debug tests");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("etag"), Some("\"v1\""));
        let mut out = Vec::new();
        resp.body.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"hello-from-ureq-transport");
        server.join().unwrap();
    }

    #[test]
    fn sequence_seeding_preserves_watermark_prevents_rollback_and_fails_closed_when_non_persistent() {
        let tmp = std::env::temp_dir().join(format!("sciget-seed-test-{}", Uuid::new_v4()));
        let legacy = PersistedUpdateSequence {
            channel: UPDATE_CHANNEL.into(),
            last_sequence: 42,
            last_digest: "sha256:1111111111111111111111111111111111111111111111111111111111111111"
                .into(),
        };

        // Fail closed when prefs are memory-only.
        let err = open_persistent_update_store(false, Some(&tmp), std::slice::from_ref(&legacy))
            .expect_err("memory-only prefs must fail closed");
        assert!(err.to_string().contains("memory-only"));

        // Durable store seeds legacy sequence on first run.
        let store = open_persistent_update_store(true, Some(&tmp), std::slice::from_ref(&legacy))
            .expect("open durable store");
        let loaded = store.load().unwrap();
        assert_eq!(
            loaded.sequence_for_channel(UPDATE_CHANNEL, UPDATE_CHANNEL),
            Some(&SequenceState {
                last_sequence: 42,
                last_digest: legacy.last_digest.clone(),
            })
        );

        // Lower legacy sequence on subsequent run NEVER regresses the store watermark.
        let older = PersistedUpdateSequence {
            channel: UPDATE_CHANNEL.into(),
            last_sequence: 10,
            last_digest: "sha256:2222222222222222222222222222222222222222222222222222222222222222"
                .into(),
        };
        seed_update_store_sequence(store.as_ref(), Some(&older), UPDATE_CHANNEL).unwrap();
        let after = store.load().unwrap();
        assert_eq!(
            after
                .sequence_for_channel(UPDATE_CHANNEL, UPDATE_CHANNEL)
                .unwrap()
                .last_sequence,
            42
        );

        // Verify UpdateEngine actually rejects a signed manifest with sequence < 42!
        let kp = generate_keypair().unwrap();
        let payload = b"rollback-payload";
        let manifest = build_and_sign_manifest(
            &ManifestBuildInput {
                app: UPDATE_APP_ID.into(),
                artifact: UPDATE_ARTIFACT_ID.into(),
                channel: UPDATE_CHANNEL.into(),
                sequence: 41,
                version: "0.2.0".into(),
                rollout_percent: 100,
                required: false,
                notes: None,
                targets: vec![TargetArtifactInput {
                    target_key: current_target_key().into(),
                    url: format!(
                        "{RELEASE_DOWNLOAD_BASE_URL}v0.2.0/Sciget-{}.tar.zst",
                        current_target_key()
                    ),
                    size: payload.len() as u64,
                    checksum: sha256_checksum(payload),
                    patches: Vec::new(),
                }],
            },
            Some(kp.secret_key()),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_clone = manifest.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                manifest_clone.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.write_all(manifest_clone.as_bytes()).unwrap();
        });

        let pub_b64 = kp.public_key_base64();
        let cfg = build_updater_config(
            "0.1.0-alpha.5",
            tmp.clone(),
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            true,
        )
        .expect("build config");
        let feed = Arc::new(PinnedFeed::for_manifest_url(&format!(
            "http://{addr}/latest.json"
        )));
        let engine = UpdateEngine::new(
            cfg,
            feed,
            Arc::new(UreqUpdateTransport::new()),
            store.clone(),
        );
        let plat = TargetPlatform {
            os: TargetOs::current().unwrap_or(TargetOs::Linux),
            arch: TargetArch::current().unwrap_or(TargetArch::X86_64),
            install: InstallKind::Linux(LinuxPkgKind::Unknown),
        };
        let err = engine
            .check_feed(plat, &[current_target_key()])
            .expect_err("sequence 41 < seeded 42 must fail with DowngradeRejected");
        assert!(
            matches!(
                err.kind(),
                rune_update::model::UpdateErrorKind::DowngradeRejected {
                    current: 42,
                    offered: 41
                }
            ),
            "unexpected error: {err:?}"
        );
        server.join().unwrap();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn updater_config_overrides_slug_bundle_id_and_platform_invariants() {
        let kp = generate_keypair().unwrap();
        let pub_b64 = kp.public_key_base64();
        let updates_dir = std::env::temp_dir().join("sciget-cfg-invariants");
        let cfg = build_updater_config(
            "0.1.0-alpha.6",
            updates_dir,
            &[pub_b64.as_str()],
            UpdateChannel::Beta,
            true,
        )
        .expect("valid config");
        assert_eq!(cfg.app_name, "Sciget");
        assert_eq!(cfg.app_slug, "sciget-app-v2");
        assert_eq!(cfg.bundle_id, "org.sciget.desktop");
        assert_eq!(cfg.build_channel, BuildChannel::Stable);
        assert_eq!(cfg.feed_channel, "beta");
        assert_eq!(cfg.trust.signature_mode, SignatureMode::Required);
        assert!(cfg.trust.enforce_monotonic_sequence);
        assert!(
            cfg.excluded_sibling_binaries
                .iter()
                .any(|s| s == "NeurodeskAppX")
        );
        assert_eq!(MACOS_VERSION_KEY, "ScigetFullVersion");

        let stable_cfg = build_updater_config(
            "0.2.0",
            std::env::temp_dir(),
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            false,
        )
        .expect("valid stable config");
        assert_eq!(stable_cfg.build_channel, BuildChannel::Stable);
        assert_eq!(stable_cfg.feed_channel, "stable");
        assert!(!stable_cfg.auto_check);

        let win_spec = build_windows_product_spec("0.1.0-alpha.6");
        assert_eq!(win_spec.app_id, "org.sciget.desktop");
        assert_eq!(win_spec.exe, "sciget-app-v2.exe");
        assert_eq!(win_spec.folder, "Sciget");
        assert!(
            win_spec
                .allowed_existing_exes
                .contains(&"Uninstall.exe".to_owned())
        );
        assert!(
            win_spec
                .allowed_existing_exes
                .contains(&"NeurodeskAppX.exe".to_owned())
        );
    }

    #[test]
    fn windows_nsis_file_preservation_copies_regular_files_and_skips_symlinks() {
        let base = std::env::temp_dir().join(format!("sciget-nsis-carry-{}", Uuid::new_v4()));
        let root = base.join("root");
        let staged = base.join("staged");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&staged).unwrap();

        fs::write(root.join("Uninstall.exe"), b"nsis-uninstaller").unwrap();
        fs::write(root.join("sciget.ico"), b"ico-data").unwrap();
        fs::write(staged.join("sciget-app-v2.exe"), b"new-app").unwrap();

        let carried = carry_windows_nsis_files(&root, &staged).expect("carry NSIS files");
        assert_eq!(carried, vec!["Uninstall.exe", "sciget.ico"]);
        assert_eq!(
            fs::read(staged.join("Uninstall.exe")).unwrap(),
            b"nsis-uninstaller"
        );
        assert_eq!(fs::read(staged.join("sciget.ico")).unwrap(), b"ico-data");

        // Does not overwrite an updated sciget.ico already shipped in the release archive.
        let staged2 = base.join("staged2");
        fs::create_dir_all(&staged2).unwrap();
        fs::write(staged2.join("sciget.ico"), b"new-ico-data").unwrap();
        let carried2 = carry_windows_nsis_files(&root, &staged2).expect("carry missing only");
        assert_eq!(carried2, vec!["Uninstall.exe"]);
        assert_eq!(
            fs::read(staged2.join("sciget.ico")).unwrap(),
            b"new-ico-data"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hooks_route_redacted_logs_and_invoke_handoff_callback() {
        let logs_dir = std::env::temp_dir().join(format!("sciget-hook-logs-{}", Uuid::new_v4()));
        let writer = RotatingLogWriter::open(logs_dir.clone()).expect("open log writer");
        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);
        let hooks = ScigetUpdateHooks::new(
            Some(writer.clone()),
            Some(Arc::new(move |_| {
                called_clone.store(true, Ordering::Release);
            })),
        );

        hooks.on_log(
            true,
            "download failed Authorization: Bearer supersecret123 token=mysecret",
        );
        hooks.on_before_handoff(HandoffKind::Relaunch);
        assert!(called.load(Ordering::Acquire));

        writer.flush();
        writer.shutdown();
        let body = fs::read_to_string(logs_dir.join("sciget.log")).unwrap();
        assert!(!body.contains("supersecret123"));
        assert!(!body.contains("mysecret"));
        assert!(body.contains("Bearer [REDACTED]"));
        assert!(body.contains("token=[REDACTED]"));
        assert!(body.contains("handoff starting (Relaunch)"));

        // External URL preflight pins strictly to official GitHub releases.
        assert!(
            hooks
                .preflight_external_url(
                    "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0"
                )
                .is_ok()
        );
        assert!(
            hooks
                .preflight_external_url("https://evil.example.com/sciget")
                .is_err()
        );

        let _ = fs::remove_dir_all(&logs_dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_delivery_mode_distinguishes_managed_unpacked_from_unmanaged_and_system_packages() {
        use rune_update::linux::unpacked::{INSTALL_SCHEMA, InstallReceipt, write_install_receipt};

        let base = std::env::temp_dir().join(format!("sciget-linux-detect-{}", Uuid::new_v4()));
        let managed_root = base.join("managed");
        let managed_bin = managed_root.join("bin/sciget-app-v2");
        fs::create_dir_all(managed_bin.parent().unwrap()).unwrap();
        fs::write(&managed_bin, b"\x7fELF-placeholder").unwrap();
        write_install_receipt(
            &managed_root,
            &InstallReceipt {
                schema: INSTALL_SCHEMA,
                channel: UPDATE_CHANNEL.into(),
                installed_at: 1,
                xdg_registered: false,
                installed_icons: Vec::new(),
            },
        )
        .unwrap();

        let alpha_cfg = build_linux_update_config("0.1.0-alpha.6");
        let stable_cfg = build_linux_update_config("0.2.0");
        assert_eq!(
            detect_linux_delivery_mode(&managed_bin, &alpha_cfg),
            InstallDeliveryMode::InPlaceManaged,
            "managed bin/sciget-app-v2 + install.json must enable in-place self-update on alpha"
        );
        assert_eq!(
            detect_linux_delivery_mode(&managed_bin, &stable_cfg),
            InstallDeliveryMode::InPlaceManaged,
            "managed install.json created on alpha must remain managed after upgrading to stable"
        );
        assert_eq!(
            alpha_cfg.updater.build_channel,
            stable_cfg.updater.build_channel,
            "alpha and stable must share one constant build channel so banner checks pass across prerelease -> stable"
        );
        assert_eq!(
            crate::updater::format_version_banner("0.2.0"),
            format!(
                "{UPDATE_APP_ID} 0.2.0 ({})",
                alpha_cfg.updater.build_channel.as_str()
            ),
            "stable staged binary banner must match running alpha build channel"
        );
        assert_eq!(
            crate::updater::format_version_banner("0.1.0-alpha.6"),
            format!(
                "{UPDATE_APP_ID} 0.1.0-alpha.6 ({})",
                stable_cfg.updater.build_channel.as_str()
            ),
            "prerelease banner must match stable build channel"
        );
        let linux_cfg = alpha_cfg;

        // Unmanaged tarball extract (no install.json) falls back to ManualDownload.
        let unmanaged_bin = base.join("tarball/sciget-app-v2");
        fs::create_dir_all(unmanaged_bin.parent().unwrap()).unwrap();
        fs::write(&unmanaged_bin, b"\x7fELF-placeholder").unwrap();
        assert!(
            matches!(
                detect_linux_delivery_mode(&unmanaged_bin, &linux_cfg),
                InstallDeliveryMode::ManualDownload { .. }
            ),
            "unmanaged tarball extract must fall back to manual download"
        );

        // System package path (/usr/bin/sciget-app-v2) falls back to PackageManaged.
        assert!(
            matches!(
                detect_linux_delivery_mode(Path::new("/usr/bin/sciget-app-v2"), &linux_cfg),
                InstallDeliveryMode::PackageManaged { .. }
            ),
            "/usr/bin/sciget-app-v2 must classify as system package managed"
        );

        // Verify MemoryUpdateStore compiles cleanly for tests while production uses open_persistent_update_store.
        let _mem = MemoryUpdateStore::default();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn manual_fallback_platform_records_verified_offer_and_returns_external_target() {
        let kp = generate_keypair().unwrap();
        let payload = b"manual-fallback-archive-bytes";
        let target_key = current_target_key();
        let manifest = build_and_sign_manifest(
            &ManifestBuildInput {
                app: UPDATE_APP_ID.into(),
                artifact: UPDATE_ARTIFACT_ID.into(),
                channel: UPDATE_CHANNEL.into(),
                sequence: 9,
                version: "0.2.0".into(),
                rollout_percent: 100,
                required: false,
                notes: Some("ignored".into()),
                targets: vec![TargetArtifactInput {
                    target_key: target_key.into(),
                    url: format!("{RELEASE_DOWNLOAD_BASE_URL}v0.2.0/Sciget-{target_key}.tar.zst"),
                    size: payload.len() as u64,
                    checksum: sha256_checksum(payload),
                    patches: Vec::new(),
                }],
            },
            Some(kp.secret_key()),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let m = manifest.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                m.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.write_all(m.as_bytes()).unwrap();
        });

        let pub_b64 = kp.public_key_base64();
        let cfg = build_updater_config(
            "0.1.0-alpha.5",
            std::env::temp_dir(),
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            true,
        )
        .unwrap();
        let feed = Arc::new(PinnedFeed::for_manifest_url(&format!(
            "http://{addr}/latest.json"
        )));
        let store: Arc<dyn UpdateStore> = Arc::new(MemoryUpdateStore::default());
        let engine = Arc::new(UpdateEngine::new(
            cfg,
            feed,
            Arc::new(UreqUpdateTransport::new()),
            store,
        ));
        let shared_offer: SharedManualOffer = Arc::new(Mutex::new(None));
        let plat = ManualFallbackPlatform::new(
            engine,
            Arc::new(ScigetUpdateHooks::new(None, None)),
            Arc::clone(&shared_offer),
        );
        let target = plat.check().expect("check succeeds");
        assert_eq!(
            target,
            Some(Target::External {
                version: "0.2.0".into(),
                url: format!("{RELEASE_TAG_BASE_URL}v0.2.0"),
            })
        );
        let recorded = shared_offer.lock().unwrap().clone().expect("offer recorded");
        assert_eq!(recorded.version, "0.2.0");
        assert_eq!(recorded.sequence, 9);
        assert_eq!(recorded.size, payload.len() as u64);
        assert_eq!(recorded.sha256_hex, Checksum::from_hex_sha256(&sha256_checksum(payload).to_hex()).unwrap().to_hex());

        server.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_unmanaged_to_managed_same_sequence_has_no_equivocation() {
        use rune_update::linux::unpacked::{INSTALL_SCHEMA, InstallReceipt, write_install_receipt};

        let kp = generate_keypair().unwrap();
        let flat_bytes = b"flat-linux-archive-bytes";
        let unpacked_bytes = b"unpacked-zst-linux-archive-bytes";
        let base_key = current_target_key();
        let zst_key = format!("{base_key}-zst");

        let manifest = build_and_sign_manifest(
            &ManifestBuildInput {
                app: UPDATE_APP_ID.into(),
                artifact: UPDATE_ARTIFACT_ID.into(),
                channel: UPDATE_CHANNEL.into(),
                sequence: 9,
                version: "0.2.0".into(),
                rollout_percent: 100,
                required: false,
                notes: None,
                targets: vec![
                    TargetArtifactInput {
                        target_key: base_key.into(),
                        url: format!("{RELEASE_DOWNLOAD_BASE_URL}v0.2.0/Sciget-{base_key}.tar.zst"),
                        size: flat_bytes.len() as u64,
                        checksum: sha256_checksum(flat_bytes),
                        patches: Vec::new(),
                    },
                    TargetArtifactInput {
                        target_key: zst_key.clone(),
                        url: format!(
                            "{RELEASE_DOWNLOAD_BASE_URL}v0.2.0/Sciget-{base_key}-unpacked.tar.zst"
                        ),
                        size: unpacked_bytes.len() as u64,
                        checksum: sha256_checksum(unpacked_bytes),
                        patches: Vec::new(),
                    },
                ],
            },
            Some(kp.secret_key()),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let m = manifest.clone();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    m.len()
                );
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(m.as_bytes()).unwrap();
            }
        });

        let tmp = std::env::temp_dir().join(format!("sciget-linux-equiv-{}", Uuid::new_v4()));
        let updates_dir = tmp.join("updates");
        let unmanaged_exe = tmp.join("unmanaged/sciget-app-v2");
        let managed_root = tmp.join("managed");
        let managed_exe = managed_root.join("bin/sciget-app-v2");
        fs::create_dir_all(unmanaged_exe.parent().unwrap()).unwrap();
        fs::create_dir_all(managed_exe.parent().unwrap()).unwrap();
        fs::write(&unmanaged_exe, b"\x7fELF-placeholder").unwrap();
        fs::write(&managed_exe, b"\x7fELF-placeholder").unwrap();
        write_install_receipt(
            &managed_root,
            &InstallReceipt {
                schema: INSTALL_SCHEMA,
                channel: UPDATE_CHANNEL.into(),
                installed_at: 1,
                xdg_registered: false,
                installed_icons: Vec::new(),
            },
        )
        .unwrap();

        let pub_b64 = kp.public_key_base64();
        let store = open_persistent_update_store(true, Some(&updates_dir), &[]).unwrap();
        let feed_url = format!("http://{addr}/latest.json");

        // 1. Unmanaged check at sequence 9 records the unpacked `-zst` digest in `store`.
        let cfg1 = build_updater_config(
            "0.1.0-alpha.6",
            updates_dir.clone(),
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            true,
        )
        .unwrap();
        let (mode1, plat1) = build_platform_backend(
            &unmanaged_exe,
            cfg1,
            Arc::new(PinnedFeed::for_manifest_url(&feed_url)),
            Arc::new(UreqUpdateTransport::new()),
            store.clone(),
            Arc::new(ScigetUpdateHooks::new(None, None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(matches!(mode1, InstallDeliveryMode::ManualDownload { .. }));
        assert!(
            matches!(plat1.check().expect("unmanaged check"), Some(Target::External { ref version, .. }) if version == "0.2.0")
        );

        // 2. Managed (`--install-linux`) check at the SAME sequence 9 against the SAME store
        // must succeed with zero equivocation error!
        let cfg2 = build_updater_config(
            "0.1.0-alpha.6",
            updates_dir,
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            true,
        )
        .unwrap();
        let (mode2, plat2) = build_platform_backend(
            &managed_exe,
            cfg2,
            Arc::new(PinnedFeed::for_manifest_url(&feed_url)),
            Arc::new(UreqUpdateTransport::new()),
            store,
            Arc::new(ScigetUpdateHooks::new(None, None)),
            Arc::new(Mutex::new(None)),
            Arc::new(Mutex::new(None)),
            Arc::new(AtomicBool::new(false)),
        );
        assert_eq!(mode2, InstallDeliveryMode::InPlaceManaged);
        assert_eq!(
            plat2.check().expect("managed check on same sequence must not trigger equivocation"),
            Some(Target::Restart("0.2.0".into()))
        );

        server.join().unwrap();
        let _ = fs::remove_dir_all(&tmp);
    }
}
