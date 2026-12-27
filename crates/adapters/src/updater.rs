//! Signed update checks backed by `rune-update`'s canonical `schema: 1` Ed25519 manifest trust
//! policy (`TrustPolicy::verify_target`) and monotonic sequence anti-rollback checks.
//!
//! Security invariants:
//! - Release builds read Ed25519 trust keys exclusively from compile-time `option_env!`
//!   (`SCIGET_UPDATE_PUBKEY` / `SCIGET_UPDATE_PUBKEY_NEXT`) so process-environment tampering
//!   cannot hijack the trust root or update feed.
//! - Runtime env overrides are permitted only in debug builds (`cfg(debug_assertions)`).
//! - Manifests must match `UPDATE_APP_ID`, `UPDATE_ARTIFACT_ID`, and the selected
//!   [`UpdateChannel`] (`"stable"` or `"beta"`). Cross-channel manifests are rejected both by
//!   explicit channel check and because `channel` is covered by the Ed25519 signature.
//! - Because `rune-update`'s Ed25519 signature covers `(app, artifact, channel, sequence, version,
//!   target_key, size, sha256)` and NOT `url` or `notes`, the download URL is pinned to the
//!   official GitHub release prefix derived from the signed `version` and unsigned `notes` are
//!   never surfaced to the UI.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rune_update::model::Checksum;
use rune_update::trust::{SequenceState, SignatureMode, TargetSigningMeta, TrustPolicy};
pub use sciget_core::UpdateChannel;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

/// Rolling stable release feed URL (`channel: "stable"`).
pub const DEFAULT_UPDATE_FEED_URL: &str =
    "https://github.com/scigetorg/sciget-app-v2/releases/download/update-feed/latest.json";
/// Rolling beta/prerelease feed URL (`channel: "beta"`).
pub const DEFAULT_BETA_UPDATE_FEED_URL: &str =
    "https://github.com/scigetorg/sciget-app-v2/releases/download/update-feed-beta/latest.json";
pub const RELEASE_DOWNLOAD_BASE_URL: &str =
    "https://github.com/scigetorg/sciget-app-v2/releases/download/";
pub const RELEASE_TAG_BASE_URL: &str = "https://github.com/scigetorg/sciget-app-v2/releases/tag/";
pub const UPDATE_APP_ID: &str = "sciget-app-v2";
pub const UPDATE_ARTIFACT_ID: &str = "desktop";
pub const UPDATE_CHANNEL: &str = "stable";
pub const UPDATE_CHANNEL_BETA: &str = "beta";
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// Hard ceiling on downloaded release archive size (512 MiB).
pub const MAX_UPDATE_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Compile-time baked Ed25519 verifying public keys (primary + rotation slot).
const COMPILED_UPDATE_PUBKEY_PRIMARY: Option<&str> = option_env!("SCIGET_UPDATE_PUBKEY");
const COMPILED_UPDATE_PUBKEY_NEXT: Option<&str> = option_env!("SCIGET_UPDATE_PUBKEY_NEXT");

/// Returns the trusted Ed25519 public keys active for this build.
///
/// In release builds, only compile-time baked keys are returned (never runtime env vars).
/// In debug builds, `SCIGET_UPDATE_PUBKEY` may also be supplied at runtime for local testing.
pub fn configured_update_pubkeys() -> Vec<String> {
    let mut keys: Vec<String> = [COMPILED_UPDATE_PUBKEY_PRIMARY, COMPILED_UPDATE_PUBKEY_NEXT]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();

    #[cfg(debug_assertions)]
    if keys.is_empty()
        && let Ok(raw) = std::env::var("SCIGET_UPDATE_PUBKEY")
    {
        for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            keys.push(part.to_owned());
        }
    }

    keys
}

/// Returns the canonical signed release feed URL for `channel`.
pub const fn feed_url_for_channel(channel: UpdateChannel) -> &'static str {
    match channel {
        UpdateChannel::Stable => DEFAULT_UPDATE_FEED_URL,
        UpdateChannel::Beta => DEFAULT_BETA_UPDATE_FEED_URL,
    }
}

/// Returns the update manifest feed URL for `channel`.
///
/// Release builds always use [`feed_url_for_channel`]; debug builds allow overriding via
/// `SCIGET_UPDATE_FEED_URL_STABLE` / `SCIGET_UPDATE_FEED_URL_BETA` (or fallback
/// `SCIGET_UPDATE_FEED_URL`) for local loopback testing.
pub fn configured_update_feed_url_for_channel(channel: UpdateChannel) -> String {
    #[cfg(debug_assertions)]
    {
        let channel_var = match channel {
            UpdateChannel::Stable => "SCIGET_UPDATE_FEED_URL_STABLE",
            UpdateChannel::Beta => "SCIGET_UPDATE_FEED_URL_BETA",
        };
        if let Ok(raw) = std::env::var(channel_var)
            && !raw.trim().is_empty()
        {
            return raw.trim().to_owned();
        }
        if let Ok(raw) = std::env::var("SCIGET_UPDATE_FEED_URL")
            && !raw.trim().is_empty()
        {
            return raw.trim().to_owned();
        }
    }
    feed_url_for_channel(channel).to_owned()
}

/// Returns the stable update manifest feed URL for this build.
pub fn configured_update_feed_url() -> String {
    configured_update_feed_url_for_channel(UpdateChannel::Stable)
}

/// Returns the constant build-channel label (`"stable"`) matching `rune-update`'s
/// channel-qualified `--version` banner & Linux `install.json` receipt contract.
///
/// Keeping one constant build channel across prerelease (`0.1.0-alpha.N`) and stable (`0.2.0`)
/// binaries guarantees managed Linux (`--install-linux`) and Windows/macOS installations can
/// switch between `Stable` and `Beta` feed channels and upgrade from prerelease to stable
/// seamlessly without channel-mismatch rejections.
pub fn build_channel_label(_version: &str) -> &'static str {
    UPDATE_CHANNEL
}

/// Formats the canonical `rune-update`-compatible version banner:
/// `sciget-app-v2 <version> (<channel>)`.
pub fn format_version_banner(version: &str) -> String {
    format!("{UPDATE_APP_ID} {version} ({})", build_channel_label(version))
}

/// Installation ownership classification for Linux builds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinuxInstallKind {
    /// Installed via system package manager (`.deb` / `.rpm` under `/usr/bin` or `/opt`).
    SystemPackage,
    /// Installed in a read-only directory where in-place updates cannot write.
    ReadOnlyDir,
    /// User-writable directory (portable tarball / user install).
    UserWritable,
}

/// Classifies a Linux executable path without using `unsafe`.
pub fn linux_install_kind_for_exe(exe: &Path) -> LinuxInstallKind {
    if exe == Path::new("/usr/bin/sciget-app-v2")
        || exe.starts_with("/usr/bin/")
        || exe.starts_with("/usr/local/bin/")
        || exe.starts_with("/opt/")
    {
        return LinuxInstallKind::SystemPackage;
    }
    if let Some(parent) = exe.parent()
        && let Ok(meta) = fs::metadata(parent)
        && meta.permissions().readonly()
    {
        return LinuxInstallKind::ReadOnlyDir;
    }
    LinuxInstallKind::UserWritable
}

/// Returns `true` when running from a system-managed Linux package (`/usr/bin/sciget-app-v2`,
/// `/usr/local/bin/...`, `/opt/...`), where updates should be applied via `apt` / `dnf`.
pub fn is_system_packaged_linux() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::env::current_exe()
            .ok()
            .is_some_and(|p| linux_install_kind_for_exe(&p) == LinuxInstallKind::SystemPackage)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Returns `true` when running the Intel (`x86_64`) macOS build under Rosetta 2 on Apple Silicon.
/// Safe off-UI check (no `unsafe_code`): invokes `sysctl -in sysctl.proc_translated`.
pub fn detect_macos_rosetta() -> bool {
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        std::process::Command::new("/usr/sbin/sysctl")
            .args(["-in", "sysctl.proc_translated"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
    }
    #[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
    {
        false
    }
}

/// Serializable mirror of `rune_update::trust::SequenceState`, keyed by update channel so
/// cross-channel manifests cannot pollute the stable anti-rollback counter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedUpdateSequence {
    #[serde(default = "default_channel")]
    pub channel: String,
    pub last_sequence: u64,
    pub last_digest: String,
}

fn default_channel() -> String {
    UPDATE_CHANNEL.to_owned()
}

impl PersistedUpdateSequence {
    pub fn from_state(channel: impl Into<String>, state: &SequenceState) -> Self {
        Self {
            channel: channel.into(),
            last_sequence: state.last_sequence,
            last_digest: state.last_digest.clone(),
        }
    }

    pub fn for_channel(channel: UpdateChannel, state: &SequenceState) -> Self {
        Self::from_state(channel.as_str(), state)
    }

    pub fn update_channel(&self) -> Option<UpdateChannel> {
        match self.channel.as_str() {
            UPDATE_CHANNEL => Some(UpdateChannel::Stable),
            UPDATE_CHANNEL_BETA => Some(UpdateChannel::Beta),
            _ => None,
        }
    }

    pub fn to_sequence_state(&self) -> SequenceState {
        SequenceState {
            last_sequence: self.last_sequence,
            last_digest: self.last_digest.clone(),
        }
    }
}

#[derive(Debug, Error)]
pub enum UpdateCheckError {
    #[error("update URL rejected by trust policy: {0}")]
    InvalidUrl(String),
    #[error("failed to fetch update manifest: {0}")]
    Network(String),
    #[error("update manifest exceeded {MAX_MANIFEST_BYTES} bytes")]
    TooLarge,
    #[error("malformed update manifest: {0}")]
    Malformed(String),
    #[error("no release target entry found for platform '{0}'")]
    TargetMissing(String),
    #[error("cryptographic signature or sequence verification failed: {0}")]
    Verification(String),
    #[error("invalid semver version '{0}'")]
    InvalidVersion(String),
    #[error("filesystem error while saving verified update: {0}")]
    Io(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckOutcome {
    UpToDate {
        current_version: String,
    },
    Available {
        version: String,
        sequence: u64,
        /// Trusted release page URL derived strictly from the cryptographically signed `version`.
        release_page_url: String,
        /// Pinned download URL verified to sit under `RELEASE_DOWNLOAD_BASE_URL` for `v{version}`.
        download_url: String,
        sha256_hex: String,
        size: u64,
    },
}

#[derive(Debug, Deserialize)]
struct ManifestV1 {
    schema: u64,
    app: String,
    artifact: String,
    channel: String,
    sequence: u64,
    release: ReleaseV1,
}

#[derive(Debug, Deserialize)]
struct ReleaseV1 {
    version: String,
    targets: BTreeMap<String, TargetV1>,
}

#[derive(Debug, Deserialize)]
struct TargetV1 {
    url: String,
    size: u64,
    sha256: Option<String>,
    signature: Option<String>,
}

/// Returns the canonical `rune-update` target key for the host OS/architecture.
pub fn current_target_key() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-aarch64",
        ("macos", "x86_64") => "darwin-x86_64",
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "aarch64") => "windows-aarch64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        _ => "unknown",
    }
}

/// Decodes standard-base64 32-byte Ed25519 verifying public keys.
pub fn decode_ed25519_public_keys(keys_b64: &[&str]) -> Result<Vec<[u8; 32]>, UpdateCheckError> {
    if keys_b64.is_empty() {
        return Err(UpdateCheckError::Verification(
            "no trusted Ed25519 public keys configured".into(),
        ));
    }
    let mut out = Vec::with_capacity(keys_b64.len());
    for raw in keys_b64 {
        let bytes = STANDARD
            .decode(raw.trim())
            .map_err(|e| UpdateCheckError::Verification(format!("bad base64 public key: {e}")))?;
        let arr: [u8; 32] = bytes.try_into().map_err(|v: Vec<u8>| {
            UpdateCheckError::Verification(format!(
                "Ed25519 public key must be 32 bytes, got {}",
                v.len()
            ))
        })?;
        out.push(arr);
    }
    Ok(out)
}

/// Parses and cryptographically verifies a canonical `rune-update` `schema: 1` manifest against
/// `trusted_pubkeys_b64`, `expected_channel`, and `previous_sequence`.
pub fn verify_signed_manifest(
    manifest_json: &str,
    trusted_pubkeys_b64: &[&str],
    expected_channel: UpdateChannel,
    current_version: &str,
    target_key: &str,
    previous_sequence: Option<&SequenceState>,
) -> Result<(UpdateCheckOutcome, Option<SequenceState>), UpdateCheckError> {
    if manifest_json.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateCheckError::TooLarge);
    }
    let doc: ManifestV1 = serde_json::from_str(manifest_json)
        .map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;
    if doc.schema != 1 {
        return Err(UpdateCheckError::Malformed(format!(
            "unsupported manifest schema {}",
            doc.schema
        )));
    }
    if doc.app != UPDATE_APP_ID || doc.artifact != UPDATE_ARTIFACT_ID {
        return Err(UpdateCheckError::Verification(format!(
            "manifest identity mismatch: got {}/{}, expected {UPDATE_APP_ID}/{UPDATE_ARTIFACT_ID}",
            doc.app, doc.artifact
        )));
    }
    let expected_channel_str = expected_channel.as_str();
    if doc.channel != expected_channel_str {
        return Err(UpdateCheckError::Verification(format!(
            "manifest channel mismatch: got '{}', expected '{expected_channel_str}'",
            doc.channel
        )));
    }

    let target = doc
        .release
        .targets
        .get(target_key)
        .ok_or_else(|| UpdateCheckError::TargetMissing(target_key.to_owned()))?;

    let sha256_hex = target
        .sha256
        .as_deref()
        .ok_or_else(|| UpdateCheckError::Malformed("target missing sha256 digest".into()))?;
    let checksum = Checksum::from_hex_sha256(sha256_hex)
        .map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;

    let pubkeys = decode_ed25519_public_keys(trusted_pubkeys_b64)?;
    let policy = TrustPolicy {
        ed25519_public_keys: pubkeys,
        signature_mode: SignatureMode::Required,
        enforce_monotonic_sequence: true,
        ..Default::default()
    };

    let meta = TargetSigningMeta {
        app: &doc.app,
        artifact: &doc.artifact,
        channel: &doc.channel,
        sequence: doc.sequence,
        version: &doc.release.version,
        target_key,
        size: target.size,
        checksum,
    };

    // Cryptographically verify the 10-field canonical Ed25519 signature and monotonic sequence
    // BEFORE trusting `version` or pinning the download URL.
    let next_seq = policy
        .verify_target(meta, target.signature.as_deref(), previous_sequence)
        .map_err(|e| UpdateCheckError::Verification(e.to_string()))?;

    let cur = Version::parse(current_version)
        .map_err(|_| UpdateCheckError::InvalidVersion(current_version.to_owned()))?;
    let offered = Version::parse(&doc.release.version)
        .map_err(|_| UpdateCheckError::InvalidVersion(doc.release.version.clone()))?;

    // Pin target.url strictly to the official GitHub releases download path for the SIGNED version.
    validate_pinned_download_url(&target.url, &doc.release.version)?;

    if offered > cur {
        let release_page_url = format!("{RELEASE_TAG_BASE_URL}v{}", doc.release.version);
        Ok((
            UpdateCheckOutcome::Available {
                version: doc.release.version,
                sequence: doc.sequence,
                release_page_url,
                download_url: target.url.clone(),
                sha256_hex: checksum.to_hex(),
                size: target.size,
            },
            next_seq,
        ))
    } else {
        Ok((
            UpdateCheckOutcome::UpToDate {
                current_version: current_version.to_owned(),
            },
            next_seq,
        ))
    }
}

/// Fetches a signed `latest.json` manifest over HTTPS (with HTTPS-only redirect enforcement)
/// and verifies it for `expected_channel`. Loopback HTTP is accepted only in debug/test builds.
pub fn check_for_updates(
    feed_url: &str,
    trusted_pubkeys_b64: &[&str],
    expected_channel: UpdateChannel,
    current_version: &str,
    target_key: &str,
    previous_sequence: Option<&SequenceState>,
) -> Result<(UpdateCheckOutcome, Option<SequenceState>), UpdateCheckError> {
    let is_loopback_http = validate_feed_url(feed_url)?;
    let config = ureq::Agent::config_builder()
        .https_only(!is_loopback_http)
        .max_redirects(5)
        .timeout_global(Some(Duration::from_secs(10)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut resp = agent
        .get(feed_url)
        .call()
        .map_err(|e| UpdateCheckError::Network(e.to_string()))?;

    let mut buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take((MAX_MANIFEST_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| UpdateCheckError::Network(e.to_string()))?;
    if buf.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateCheckError::TooLarge);
    }
    let body =
        String::from_utf8(buf).map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;
    verify_signed_manifest(
        &body,
        trusted_pubkeys_b64,
        expected_channel,
        current_version,
        target_key,
        previous_sequence,
    )
}

fn validate_feed_url(raw: &str) -> Result<bool, UpdateCheckError> {
    let parsed = Url::parse(raw).map_err(|_| UpdateCheckError::InvalidUrl(raw.to_owned()))?;
    if parsed.scheme() == "https" {
        return Ok(false);
    }
    #[cfg(debug_assertions)]
    if parsed.scheme() == "http" && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost")) {
        return Ok(true);
    }
    Err(UpdateCheckError::InvalidUrl(raw.to_owned()))
}

/// Ensures `target.url` cannot be hijacked to an arbitrary origin or mismatched tag, since
/// `rune-update`'s Ed25519 signature covers `version` + `sha256` + `size` rather than `url`.
pub fn validate_pinned_download_url(raw: &str, signed_version: &str) -> Result<(), UpdateCheckError> {
    let parsed = Url::parse(raw).map_err(|_| UpdateCheckError::InvalidUrl(raw.to_owned()))?;
    if parsed.scheme() != "https" || parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(UpdateCheckError::InvalidUrl(raw.to_owned()));
    }
    let expected_prefix = format!("{RELEASE_DOWNLOAD_BASE_URL}v{signed_version}/");
    if !raw.starts_with(&expected_prefix) {
        return Err(UpdateCheckError::InvalidUrl(format!(
            "download URL must begin with '{expected_prefix}', got '{raw}'"
        )));
    }
    let filename = &raw[expected_prefix.len()..];
    if !is_safe_archive_filename(filename) {
        return Err(UpdateCheckError::InvalidUrl(raw.to_owned()));
    }
    Ok(())
}

pub(crate) fn is_safe_archive_filename(filename: &str) -> bool {
    !filename.is_empty()
        && !filename.contains('/')
        && !filename.contains('\\')
        && !filename.contains("..")
        && !filename.starts_with('.')
}

fn validate_download_target(
    download_url: &str,
    signed_version: &str,
) -> Result<(String, bool), UpdateCheckError> {
    #[cfg(debug_assertions)]
    {
        if let Ok(parsed) = Url::parse(download_url)
            && parsed.scheme() == "http"
            && matches!(parsed.host_str(), Some("127.0.0.1" | "localhost"))
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && let Some(filename) = parsed.path_segments().and_then(|mut s| s.next_back())
            && is_safe_archive_filename(filename)
        {
            return Ok((filename.to_owned(), true));
        }
    }

    validate_pinned_download_url(download_url, signed_version)?;
    let prefix = format!("{RELEASE_DOWNLOAD_BASE_URL}v{signed_version}/");
    let filename = download_url[prefix.len()..].to_owned();
    Ok((filename, false))
}

/// Default private per-user directory where verified update archives are staged.
pub fn default_update_download_dir() -> PathBuf {
    crate::logging::default_app_data_dir().join("updates")
}

/// Returns the private per-user update staging directory, failing closed when no private user
/// data directory is configured instead of falling back to a shared temp path.
pub fn private_update_download_dir() -> Result<PathBuf, UpdateCheckError> {
    crate::logging::private_app_data_dir()
        .map(|d| d.join("updates"))
        .ok_or_else(|| {
            UpdateCheckError::Io(
                "private user data directory unavailable for update staging".into(),
            )
        })
}

struct PartFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Downloads a signed release artifact over HTTPS, streams it through SHA-256 verification against
/// the Ed25519-signed `expected_sha256_hex` and `expected_size`, and atomically promotes it to
/// `dest_dir/<filename>`. Any size/hash/network error deletes the temporary `.part` file.
pub fn download_and_verify_update(
    download_url: &str,
    signed_version: &str,
    expected_sha256_hex: &str,
    expected_size: u64,
    dest_dir: &Path,
) -> Result<PathBuf, UpdateCheckError> {
    download_and_verify_update_with_progress(
        download_url,
        signed_version,
        expected_sha256_hex,
        expected_size,
        dest_dir,
        |_, _| {},
    )
}

/// Same as [`download_and_verify_update`], invoking `on_progress(downloaded_bytes, total_bytes)`
/// at throttled ≥5% progress milestones and on completion.
pub fn download_and_verify_update_with_progress(
    download_url: &str,
    signed_version: &str,
    expected_sha256_hex: &str,
    expected_size: u64,
    dest_dir: &Path,
    mut on_progress: impl FnMut(u64, u64),
) -> Result<PathBuf, UpdateCheckError> {
    if expected_size == 0 || expected_size > MAX_UPDATE_ARCHIVE_BYTES {
        return Err(UpdateCheckError::Verification(format!(
            "unexpected update archive size {expected_size} bytes"
        )));
    }
    let expected_checksum = Checksum::from_hex_sha256(expected_sha256_hex)
        .map_err(|e| UpdateCheckError::Malformed(e.to_string()))?;
    let expected_hex = expected_checksum.to_hex();

    let (filename, is_loopback_http) = validate_download_target(download_url, signed_version)?;
    ensure_private_update_dir(dest_dir)?;

    // Isolate each verified archive inside an immutable `(version, sha256_prefix)` subdirectory
    // so an out-of-order superseded download can never overwrite a newer verified archive.
    let artifact_subdir_name = immutable_artifact_dir_name(signed_version, &expected_hex);
    let artifact_dir = dest_dir.join(artifact_subdir_name);
    ensure_private_update_dir(&artifact_dir)?;

    let part_path = artifact_dir.join(format!("{filename}.{}.part", Uuid::new_v4()));
    let mut guard = PartFileGuard::new(part_path.clone());

    let config = ureq::Agent::config_builder()
        .https_only(!is_loopback_http)
        .max_redirects(5)
        .timeout_global(Some(Duration::from_secs(300)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut resp = agent
        .get(download_url)
        .call()
        .map_err(|e| UpdateCheckError::Network(e.to_string()))?;

    let file = {
        let mut opts = fs::OpenOptions::new();
        opts.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let f = opts
            .open(&part_path)
            .map_err(|e| UpdateCheckError::Io(e.to_string()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|e| UpdateCheckError::Io(e.to_string()))?;
        }
        f
    };
    let mut writer = BufWriter::new(file);
    let mut reader = resp.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut last_bucket: u64 = 0;
    on_progress(0, expected_size);

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| UpdateCheckError::Network(e.to_string()))?;
        if n == 0 {
            break;
        }
        written = written.saturating_add(n as u64);
        if written > expected_size {
            return Err(UpdateCheckError::Verification(format!(
                "downloaded archive exceeded signed size ({expected_size} bytes)"
            )));
        }
        hasher.update(&buf[..n]);
        writer
            .write_all(&buf[..n])
            .map_err(|e| UpdateCheckError::Io(e.to_string()))?;

        let pct_bucket = written.saturating_mul(20) / expected_size;
        if pct_bucket > last_bucket || written == expected_size {
            last_bucket = pct_bucket;
            on_progress(written, expected_size);
        }
    }

    writer
        .flush()
        .map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    drop(writer);

    if written != expected_size {
        return Err(UpdateCheckError::Verification(format!(
            "downloaded archive size mismatch: expected {expected_size} bytes, got {written}"
        )));
    }

    let digest = hasher.finalize();
    let mut actual_hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut actual_hex, "{byte:02x}");
    }
    if actual_hex != expected_hex {
        return Err(UpdateCheckError::Verification(format!(
            "SHA-256 mismatch: expected {expected_hex}, got {actual_hex}"
        )));
    }

    let final_path = artifact_dir.join(&filename);
    #[cfg(target_os = "windows")]
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path).map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    guard.disarm();
    Ok(final_path)
}

fn ensure_private_update_dir(dir: &Path) -> Result<(), UpdateCheckError> {
    fs::create_dir_all(dir).map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    let meta = fs::symlink_metadata(dir).map_err(|e| UpdateCheckError::Io(e.to_string()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(UpdateCheckError::Io(format!(
            "refusing to write update archive into non-directory or symlink {}",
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

fn immutable_artifact_dir_name(signed_version: &str, sha256_hex: &str) -> String {
    let safe_ver: String = signed_version
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let short_digest = &sha256_hex[..sha256_hex.len().min(16)];
    format!("{safe_ver}-{short_digest}")
}

#[cfg(test)]
mod tests {
    use rune_update::packaging::{
        ManifestBuildInput, TargetArtifactInput, build_and_sign_manifest, generate_keypair,
        sha256_checksum,
    };

    use super::*;

    #[allow(clippy::too_many_arguments)]
    fn make_manifest(
        kp: Option<&rune_update::packaging::Ed25519Keypair>,
        app: &str,
        artifact: &str,
        channel: &str,
        sequence: u64,
        version: &str,
        url: &str,
        payload: &[u8],
    ) -> String {
        build_and_sign_manifest(
            &ManifestBuildInput {
                app: app.into(),
                artifact: artifact.into(),
                channel: channel.into(),
                sequence,
                version: version.into(),
                rollout_percent: 100,
                required: false,
                notes: Some("Unsigned release note".into()),
                targets: vec![TargetArtifactInput {
                    target_key: "linux-x86_64".into(),
                    url: url.into(),
                    size: payload.len() as u64,
                    checksum: sha256_checksum(payload),
                    patches: Vec::new(),
                }],
            },
            kp.map(|k| k.secret_key()),
        )
        .expect("build manifest")
    }

    #[test]
    fn signed_manifest_verifies_updates_and_rejects_tampering_rollback_and_equivocation() {
        let kp = generate_keypair().expect("generate Ed25519 keypair");
        let pub_b64 = kp.public_key_base64();
        let payload = b"fake-signed-sciget-tar-zst-payload";
        let valid_url =
            "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst";

        let manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            5,
            "0.2.0",
            valid_url,
            payload,
        );

        // Newer version passes Ed25519 verification and pins release_page_url & download_url.
        let (outcome, seq) = verify_signed_manifest(
            &manifest,
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            "0.1.0-alpha.1",
            "linux-x86_64",
            None,
        )
        .expect("verify valid manifest");
        match outcome {
            UpdateCheckOutcome::Available {
                version,
                sequence,
                release_page_url,
                download_url,
                ..
            } => {
                assert_eq!(version, "0.2.0");
                assert_eq!(sequence, 5);
                assert_eq!(
                    release_page_url,
                    "https://github.com/scigetorg/sciget-app-v2/releases/tag/v0.2.0"
                );
                assert_eq!(download_url, valid_url);
            }
            other => panic!("expected Available, got {other:?}"),
        }
        let seq = seq.expect("monotonic sequence state");
        assert_eq!(seq.last_sequence, 5);

        // Same version + same sequence + same digest reports UpToDate.
        let (up_to_date, _) = verify_signed_manifest(
            &manifest,
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            "0.2.0",
            "linux-x86_64",
            Some(&seq),
        )
        .expect("same version ok");
        assert!(matches!(up_to_date, UpdateCheckOutcome::UpToDate { .. }));

        // Equivocation (same sequence 5, different payload digest) is rejected!
        let equiv_manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            5,
            "0.2.0",
            valid_url,
            b"different-payload-bytes-at-same-sequence",
        );
        assert!(matches!(
            verify_signed_manifest(
                &equiv_manifest,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                Some(&seq),
            ),
            Err(UpdateCheckError::Verification(_))
        ));

        // Tampering with size breaks canonical Ed25519 signature verification.
        let tampered = manifest.replace(
            &format!("\"size\": {}", payload.len()),
            &format!("\"size\": {}", payload.len() + 1),
        );
        assert!(matches!(
            verify_signed_manifest(
                &tampered,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));

        // Sequence rollback (sequence 4 after 5) is strictly rejected even with a valid signature.
        let rollback_manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            4,
            "0.3.0",
            "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.3.0/Sciget-linux-x86_64.tar.zst",
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &rollback_manifest,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.2.0",
                "linux-x86_64",
                Some(&seq),
            ),
            Err(UpdateCheckError::Verification(_))
        ));
    }

    #[test]
    fn manifest_rejects_url_hijack_channel_mismatch_wrong_key_unsigned_and_oversized() {
        let kp = generate_keypair().expect("kp1");
        let other_kp = generate_keypair().expect("kp2");
        let pub_b64 = kp.public_key_base64();
        let other_pub_b64 = other_kp.public_key_base64();
        let payload = b"sciget-binary";
        let good_url =
            "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst";

        // C2: Attacker replaces target.url in signed manifest with an evil HTTPS origin.
        let evil_url_manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            1,
            "0.2.0",
            "https://evil.example/Sciget-linux-x86_64.tar.zst",
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &evil_url_manifest,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::InvalidUrl(_))
        ));

        // C2: Attacker points target.url to a different version tag than the signed version.
        let wrong_tag_url = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            1,
            "0.2.0",
            "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.1.0/Sciget-linux-x86_64.tar.zst",
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &wrong_tag_url,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::InvalidUrl(_))
        ));

        // Cross-channel spoofing: beta-signed manifest is rejected by Stable client,
        // and even editing the JSON channel field to "stable" fails Ed25519 signature verification.
        let beta_manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL_BETA,
            99,
            "0.2.0",
            good_url,
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &beta_manifest,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));
        let tampered_beta_as_stable =
            beta_manifest.replace("\"channel\": \"beta\"", "\"channel\": \"stable\"");
        assert!(matches!(
            verify_signed_manifest(
                &tampered_beta_as_stable,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));

        // Reverse cross-channel spoofing: stable-signed manifest is rejected by Beta client,
        // and editing the JSON channel field to "beta" fails Ed25519 signature verification.
        let stable_manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            100,
            "0.2.0",
            good_url,
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &stable_manifest,
                &[pub_b64.as_str()],
                UpdateChannel::Beta,
                "0.1.0-alpha.5",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));
        let tampered_stable_as_beta =
            stable_manifest.replace("\"channel\": \"stable\"", "\"channel\": \"beta\"");
        assert!(matches!(
            verify_signed_manifest(
                &tampered_stable_as_beta,
                &[pub_b64.as_str()],
                UpdateChannel::Beta,
                "0.1.0-alpha.5",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));

        // Beta client accepts legitimately beta-signed manifest (including stable SemVer releases
        // re-signed for the beta feed so beta users are never stranded when stable ships).
        let (beta_outcome, beta_seq) = verify_signed_manifest(
            &beta_manifest,
            &[pub_b64.as_str()],
            UpdateChannel::Beta,
            "0.1.0-alpha.5",
            "linux-x86_64",
            None,
        )
        .expect("beta client accepts beta-signed manifest");
        assert!(matches!(
            beta_outcome,
            UpdateCheckOutcome::Available {
                ref version,
                sequence: 99,
                ..
            } if version == "0.2.0"
        ));
        assert_eq!(beta_seq.expect("beta sequence").last_sequence, 99);

        // App/artifact identity mismatch is rejected.
        let wrong_app = make_manifest(
            Some(&kp),
            "other-app",
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            1,
            "0.2.0",
            good_url,
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &wrong_app,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));

        // Unsigned manifest is rejected (SignatureMode::Required).
        let unsigned = make_manifest(
            None,
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            1,
            "0.2.0",
            good_url,
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &unsigned,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));

        // Wrong verifying key is rejected.
        let valid = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            1,
            "0.2.0",
            good_url,
            payload,
        );
        assert!(matches!(
            verify_signed_manifest(
                &valid,
                &[other_pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::Verification(_))
        ));

        // Missing target key returns TargetMissing.
        assert!(matches!(
            verify_signed_manifest(
                &valid,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "darwin-aarch64",
                None
            ),
            Err(UpdateCheckError::TargetMissing(_))
        ));

        // Non-HTTPS remote feed URL is rejected.
        assert!(matches!(
            validate_feed_url("http://example.com/latest.json"),
            Err(UpdateCheckError::InvalidUrl(_))
        ));

        // Oversized manifest body is rejected.
        let huge = " ".repeat(MAX_MANIFEST_BYTES + 1);
        assert!(matches!(
            verify_signed_manifest(
                &huge,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None
            ),
            Err(UpdateCheckError::TooLarge)
        ));

        // Feed URL mapping strictly separates stable and beta rolling feeds, both via the static
        // mapper and the runtime configured URL resolver.
        assert_eq!(
            feed_url_for_channel(UpdateChannel::Stable),
            DEFAULT_UPDATE_FEED_URL
        );
        assert_eq!(
            feed_url_for_channel(UpdateChannel::Beta),
            DEFAULT_BETA_UPDATE_FEED_URL
        );
        assert!(DEFAULT_UPDATE_FEED_URL.ends_with("/update-feed/latest.json"));
        assert!(DEFAULT_BETA_UPDATE_FEED_URL.ends_with("/update-feed-beta/latest.json"));
        if std::env::var_os("SCIGET_UPDATE_FEED_URL").is_none()
            && std::env::var_os("SCIGET_UPDATE_FEED_URL_STABLE").is_none()
            && std::env::var_os("SCIGET_UPDATE_FEED_URL_BETA").is_none()
        {
            assert_eq!(
                configured_update_feed_url_for_channel(UpdateChannel::Stable),
                DEFAULT_UPDATE_FEED_URL
            );
            assert_eq!(
                configured_update_feed_url_for_channel(UpdateChannel::Beta),
                DEFAULT_BETA_UPDATE_FEED_URL
            );
            assert_ne!(
                configured_update_feed_url_for_channel(UpdateChannel::Stable),
                configured_update_feed_url_for_channel(UpdateChannel::Beta),
                "runtime URL resolver must distinguish stable and beta feeds"
            );
        }
    }

    fn spawn_single_response_server(body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::Write as _;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req_buf = [0u8; 1024];
                let _ = stream.read(&mut req_buf);
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes());
                let _ = stream.write_all(&body);
                let _ = stream.flush();
            }
        });
        (
            format!("http://127.0.0.1:{port}/Sciget-linux-x86_64.tar.zst"),
            handle,
        )
    }

    #[test]
    fn download_and_verify_update_checks_sha256_and_size_and_cleans_up_on_mismatch() {
        let payload = b"verified-sciget-release-archive-bytes-0123456789".to_vec();
        let checksum = sha256_checksum(&payload).to_hex();
        let tmp_dir = std::env::temp_dir().join(format!("sciget-upd-test-{}", Uuid::new_v4()));

        // Happy path: matching SHA-256 and exact byte length promotes atomically into an
        // immutable digest-qualified directory.
        let (url, srv) = spawn_single_response_server(payload.clone());
        let saved = download_and_verify_update(
            &url,
            "0.2.0",
            &checksum,
            payload.len() as u64,
            &tmp_dir,
        )
        .expect("verified download should succeed");
        let _ = srv.join();
        assert_eq!(
            saved,
            tmp_dir
                .join(format!("0.2.0-{}", &checksum[..16]))
                .join("Sciget-linux-x86_64.tar.zst")
        );
        assert_eq!(fs::read(&saved).unwrap(), payload);

        // Out-of-order completion: a newer archive (v0.3.0) completes first, then an older
        // superseded archive (v0.2.0) with the same filename completes later; the newer archive's
        // path and file contents must remain untouched.
        let newer_payload = b"newer-v0.3.0-verified-release-archive-bytes-999999".to_vec();
        let newer_checksum = sha256_checksum(&newer_payload).to_hex();
        let (newer_url, newer_srv) = spawn_single_response_server(newer_payload.clone());
        let newer_saved = download_and_verify_update(
            &newer_url,
            "0.3.0",
            &newer_checksum,
            newer_payload.len() as u64,
            &tmp_dir,
        )
        .expect("newer download succeeds");
        let _ = newer_srv.join();
        let (older_url, older_srv) = spawn_single_response_server(payload.clone());
        let older_saved = download_and_verify_update(
            &older_url,
            "0.2.0",
            &checksum,
            payload.len() as u64,
            &tmp_dir,
        )
        .expect("older out-of-order download succeeds in its own digest dir");
        let _ = older_srv.join();
        assert_ne!(newer_saved, older_saved);
        assert_eq!(fs::read(&newer_saved).unwrap(), newer_payload);
        assert_eq!(fs::read(&older_saved).unwrap(), payload);

        // Tampered bytes (same length, different content) must fail and leave no .part files.
        let mut tampered = payload.clone();
        tampered[0] ^= 0xff;
        let bad_dir = tmp_dir.join("tampered");
        let (bad_url, bad_srv) = spawn_single_response_server(tampered);
        let err = download_and_verify_update(
            &bad_url,
            "0.2.0",
            &checksum,
            payload.len() as u64,
            &bad_dir,
        )
        .unwrap_err();
        let _ = bad_srv.join();
        assert!(matches!(err, UpdateCheckError::Verification(_)));
        let bad_subdir = bad_dir.join(format!("0.2.0-{}", &checksum[..16]));
        assert_eq!(fs::read_dir(&bad_subdir).unwrap().count(), 0);

        // Truncated/oversized download must fail and leave no .part files.
        let short_dir = tmp_dir.join("short");
        let (short_url, short_srv) = spawn_single_response_server(payload[..10].to_vec());
        let err = download_and_verify_update(
            &short_url,
            "0.2.0",
            &checksum,
            payload.len() as u64,
            &short_dir,
        )
        .unwrap_err();
        let _ = short_srv.join();
        assert!(matches!(err, UpdateCheckError::Verification(_)));
        let short_subdir = short_dir.join(format!("0.2.0-{}", &checksum[..16]));
        assert_eq!(fs::read_dir(&short_subdir).unwrap().count(), 0);

        // Progress callback reports monotonic byte counts culminating in exact size.
        let prog_dir = tmp_dir.join("progress");
        let (prog_url, prog_srv) = spawn_single_response_server(payload.clone());
        let mut updates = Vec::new();
        download_and_verify_update_with_progress(
            &prog_url,
            "0.2.0",
            &checksum,
            payload.len() as u64,
            &prog_dir,
            |done, total| updates.push((done, total)),
        )
        .expect("progress download succeeds");
        let _ = prog_srv.join();
        assert!(!updates.is_empty());
        assert_eq!(updates.first().copied(), Some((0, payload.len() as u64)));
        assert_eq!(
            updates.last().copied(),
            Some((payload.len() as u64, payload.len() as u64))
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn version_banner_and_linux_install_kind_match_contracts() {
        assert_eq!(
            format_version_banner("0.1.0-alpha.3"),
            "sciget-app-v2 0.1.0-alpha.3 (stable)"
        );
        assert_eq!(format_version_banner("1.2.0"), "sciget-app-v2 1.2.0 (stable)");
        assert_eq!(
            linux_install_kind_for_exe(Path::new("/usr/bin/sciget-app-v2")),
            LinuxInstallKind::SystemPackage
        );
        assert_eq!(
            linux_install_kind_for_exe(Path::new("/opt/sciget/bin/sciget-app-v2")),
            LinuxInstallKind::SystemPackage
        );
        assert_eq!(
            linux_install_kind_for_exe(Path::new("/home/user/.local/bin/sciget-app-v2")),
            LinuxInstallKind::UserWritable
        );
    }

    #[test]
    fn check_for_updates_end_to_end_enforces_channel_isolation_over_http() {
        let kp = generate_keypair().expect("generate keypair");
        let pub_b64 = kp.public_key_base64();
        let payload = b"dual-channel-e2e-payload";

        let stable_manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL,
            10,
            "0.2.0",
            "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0/Sciget-linux-x86_64.tar.zst",
            payload,
        );
        let beta_manifest = make_manifest(
            Some(&kp),
            UPDATE_APP_ID,
            UPDATE_ARTIFACT_ID,
            UPDATE_CHANNEL_BETA,
            20,
            "0.2.0-beta.1",
            "https://github.com/scigetorg/sciget-app-v2/releases/download/v0.2.0-beta.1/Sciget-linux-x86_64.tar.zst",
            payload,
        );

        // Matching channels succeed over loopback HTTP.
        let (stable_url, s1) = spawn_single_response_server(stable_manifest.as_bytes().to_vec());
        let (out_s, seq_s) = check_for_updates(
            &stable_url,
            &[pub_b64.as_str()],
            UpdateChannel::Stable,
            "0.1.0",
            "linux-x86_64",
            None,
        )
        .expect("stable check accepts stable manifest");
        let _ = s1.join();
        assert!(matches!(out_s, UpdateCheckOutcome::Available { ref version, .. } if version == "0.2.0"));
        assert_eq!(seq_s.expect("stable seq").last_sequence, 10);

        let (beta_url, s2) = spawn_single_response_server(beta_manifest.as_bytes().to_vec());
        let (out_b, seq_b) = check_for_updates(
            &beta_url,
            &[pub_b64.as_str()],
            UpdateChannel::Beta,
            "0.1.0-alpha.5",
            "linux-x86_64",
            None,
        )
        .expect("beta check accepts beta manifest");
        let _ = s2.join();
        assert!(matches!(out_b, UpdateCheckOutcome::Available { ref version, .. } if version == "0.2.0-beta.1"));
        assert_eq!(seq_b.expect("beta seq").last_sequence, 20);

        // Cross-channel manifests are rejected in both directions.
        let (bad_stable_url, s3) = spawn_single_response_server(beta_manifest.into_bytes());
        assert!(matches!(
            check_for_updates(
                &bad_stable_url,
                &[pub_b64.as_str()],
                UpdateChannel::Stable,
                "0.1.0",
                "linux-x86_64",
                None,
            ),
            Err(UpdateCheckError::Verification(_))
        ));
        let _ = s3.join();

        let (bad_beta_url, s4) = spawn_single_response_server(stable_manifest.into_bytes());
        assert!(matches!(
            check_for_updates(
                &bad_beta_url,
                &[pub_b64.as_str()],
                UpdateChannel::Beta,
                "0.1.0-alpha.5",
                "linux-x86_64",
                None,
            ),
            Err(UpdateCheckError::Verification(_))
        ));
        let _ = s4.join();
    }
}
