//! Backend adapters, catalog caching, release history, legacy settings import, prefs, and telemetry.

pub mod builtin_vm;
pub mod catalog_store;
pub mod container;
pub mod legacy_import;
pub mod logging;
pub mod nfs;
pub mod prefs;
pub mod releases;
pub mod telemetry;
pub mod updater;
pub mod updater_service;

pub use builtin_vm::{
    BuiltinVmAdapter, BuiltinVmConfig, BuiltinVmDiagnostics, NDAPPX_BIN_ENV, NDAPPX_CACHE_DIR_ENV,
    NDAPPX_POLL_MS_ENV, PreflightOutcome, PullOutcome, ShutdownOutcome, StartOutcome,
    allocate_loopback_jupyter_port, default_ndappx_cache_dir, expand_storage_dir,
    resolve_ndappx_executable, validate_guest_env,
};
pub use catalog_store::{CatalogSource, CatalogStore, CatalogStoreError, LoadedCatalog};
pub use container::{
    ContainerError, detect_shared_host, probe_container_engine, pull_container_image,
    start_container, stop_owned_container, wait_for_jupyter_ready,
};
pub use legacy_import::{ImportSummary, import_legacy_electron_settings};
pub use logging::{
    AppLoggingInit, DEFAULT_LOG_MAX_BYTES, DEFAULT_LOG_MAX_FILES, MAX_FAILURE_SNAPSHOTS,
    RotatingLogWriter, default_app_data_dir, init_app_logging, init_app_logging_in,
    private_app_data_dir, private_logs_dir, redact_secrets, write_failure_snapshot,
};
pub use nfs::{MountEntry, detect_nfs_on_linux, find_mount_for_path, is_nfs_mount, parse_proc_mounts};
pub use prefs::{
    default_settings_path, load_settings, load_settings_from, save_settings, save_settings_to,
};
pub use releases::{fetch_release_tags, parse_release_tags};
pub use telemetry::{TelemetryEvent, build_telemetry_event};
pub use updater::{
    DEFAULT_BETA_UPDATE_FEED_URL, DEFAULT_UPDATE_FEED_URL, LinuxInstallKind,
    MAX_UPDATE_ARCHIVE_BYTES, PersistedUpdateSequence, RELEASE_DOWNLOAD_BASE_URL,
    RELEASE_TAG_BASE_URL, UPDATE_APP_ID, UPDATE_ARTIFACT_ID, UPDATE_CHANNEL, UPDATE_CHANNEL_BETA,
    UpdateChannel, UpdateCheckError, UpdateCheckOutcome, build_channel_label, check_for_updates,
    configured_update_feed_url, configured_update_feed_url_for_channel, configured_update_pubkeys,
    current_target_key, default_update_download_dir, detect_macos_rosetta,
    download_and_verify_update, download_and_verify_update_with_progress, feed_url_for_channel,
    format_version_banner, is_system_packaged_linux, linux_install_kind_for_exe,
    private_update_download_dir, validate_pinned_download_url, verify_signed_manifest,
};
pub use updater_service::{
    APP_BUNDLE_ID, InstallDeliveryMode, LINUX_BUNDLED_NDAPPX_REL, MACOS_VERSION_KEY,
    ManualFallbackPlatform, ManualUpdateOffer, PinnedFeed, ScigetUpdateHooks, SharedManualOffer,
    SharedStageDeniedFallback, SharedVerifiedVersion, UreqUpdateTransport,
    WINDOWS_NSIS_PRESERVE_FILES, build_apply_host_config, build_platform_backend,
    build_updater_config, build_windows_product_spec, carry_windows_nsis_files,
    detect_install_delivery_mode, is_allowed_external_release_url, is_pinned_release_asset_url,
    open_persistent_update_store, seed_update_store_sequence,
};
#[cfg(target_os = "linux")]
pub use updater_service::{build_linux_update_config, detect_linux_delivery_mode};
#[cfg(target_os = "macos")]
pub use updater_service::{build_macos_supervisor_options, build_macos_update_config};

use sciget_core::{Catalog, CatalogError};
use semver::Version;

pub const BUNDLED_DOMAINS_JSON: &str = include_str!("../../../assets/bundled-domains.json");

/// Loads and validates the bundled offline catalog snapshot.
pub fn load_bundled_catalog(app_version: &Version) -> Result<Catalog, CatalogError> {
    Catalog::parse_domains_json(BUNDLED_DOMAINS_JSON, app_version, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_catalog_loads_cleanly() {
        let cat = load_bundled_catalog(&Version::new(2, 2, 0)).unwrap();
        assert!(cat.get("neuroimaging").is_some());
    }
}
