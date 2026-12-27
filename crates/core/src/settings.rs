use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    BuiltinVm,
    Docker,
    Podman,
}

impl BackendKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::BuiltinVm => "Built-in VM",
            Self::Docker => "Docker",
            Self::Podman => "Podman",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum GpuChoice {
    #[default]
    Auto,
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum HomeMode {
    #[default]
    Persistent,
    Ephemeral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum CvmfsMode {
    #[default]
    Stream,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum TelemetryConsent {
    #[default]
    Unset,
    On,
    Off,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub const ALL: [Self; 2] = [Self::Stable, Self::Beta];

    /// Returns the signed manifest wire identifier (`"stable"` or `"beta"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    /// Returns the human-readable UI label (`"Stable"` or `"Beta"`).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Beta => "Beta",
        }
    }

    /// Returns the default channel for a SemVer version string: prereleases (containing `-`)
    /// default to [`UpdateChannel::Beta`], while non-prereleases default to
    /// [`UpdateChannel::Stable`].
    pub fn for_version(version: &str) -> Self {
        if version.contains('-') {
            Self::Beta
        } else {
            Self::Stable
        }
    }

    /// Returns the default channel matching this binary's compile-time package version.
    pub fn default_for_build() -> Self {
        Self::for_version(env!("CARGO_PKG_VERSION"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Resources,
    Storage,
    Privacy,
    Updates,
    Advanced,
}

impl SettingsTab {
    pub const ALL: [Self; 6] = [
        Self::General,
        Self::Resources,
        Self::Storage,
        Self::Privacy,
        Self::Updates,
        Self::Advanced,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Resources => "Resources",
            Self::Storage => "Storage",
            Self::Privacy => "Privacy",
            Self::Updates => "Updates",
            Self::Advanced => "Advanced",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resources {
    pub cpus: u32,
    pub memory_mib: u32,
    pub display_width: u32,
    pub display_height: u32,
    pub gpu: GpuChoice,
}

impl Default for Resources {
    fn default() -> Self {
        Self {
            cpus: 4,
            memory_mib: 8192,
            display_width: 1440,
            display_height: 900,
            gpu: GpuChoice::Auto,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareMount {
    pub host_path: String,
    pub guest_path: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    pub default_backend: BackendKind,
    pub theme: ThemeMode,
    pub keep_running_in_tray: bool,
    pub resources: Resources,
    pub storage_directory: String,
    pub extra_shares: Vec<ShareMount>,
    pub home_mode: HomeMode,
    pub cvmfs_mode: CvmfsMode,
    pub cvmfs_cache_limit_bytes: u64,
    pub telemetry_consent: TelemetryConsent,
    pub auto_check_updates: bool,
    /// Explicit user release-channel selection, or `None` to follow this build's default channel
    /// (`Beta` for SemVer prereleases, `Stable` for stable releases).
    #[serde(default)]
    pub update_channel: Option<UpdateChannel>,
    pub custom_env: BTreeMap<String, String>,
    pub favorites: Vec<String>,
    pub recent_remote_urls: Vec<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_backend: BackendKind::BuiltinVm,
            theme: ThemeMode::System,
            keep_running_in_tray: true,
            resources: Resources::default(),
            storage_directory: "~/neurodesktop-storage".to_owned(),
            extra_shares: Vec::new(),
            home_mode: HomeMode::Persistent,
            cvmfs_mode: CvmfsMode::Stream,
            cvmfs_cache_limit_bytes: 5 * 1024 * 1024 * 1024,
            telemetry_consent: TelemetryConsent::Unset,
            auto_check_updates: true,
            update_channel: None,
            custom_env: BTreeMap::new(),
            favorites: Vec::new(),
            recent_remote_urls: Vec::new(),
        }
    }
}

impl Settings {
    /// Returns the effective update channel: the user's explicit selection if set, otherwise
    /// the running binary's default channel (`Beta` for prereleases, `Stable` for stable builds).
    pub fn effective_update_channel(&self) -> UpdateChannel {
        self.update_channel
            .unwrap_or_else(UpdateChannel::default_for_build)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_channel_defaults_match_semver_prerelease_contract() {
        assert_eq!(UpdateChannel::for_version("0.1.0-alpha.5"), UpdateChannel::Beta);
        assert_eq!(UpdateChannel::for_version("0.2.0-beta.1"), UpdateChannel::Beta);
        assert_eq!(UpdateChannel::for_version("0.1.0"), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::for_version("1.0.0"), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::Stable.as_str(), "stable");
        assert_eq!(UpdateChannel::Beta.as_str(), "beta");
    }

    #[test]
    fn legacy_settings_without_update_channel_deserialize_unset_and_follow_build_default() {
        let legacy_json = r#"{
            "default_backend": "docker",
            "theme": "dark",
            "keep_running_in_tray": false,
            "resources": {
                "cpus": 6,
                "memory_mib": 12288,
                "display_width": 1440,
                "display_height": 900,
                "gpu": "off"
            },
            "storage_directory": "/data/neuro",
            "extra_shares": [],
            "home_mode": "ephemeral",
            "cvmfs_mode": "download",
            "cvmfs_cache_limit_bytes": 1073741824,
            "telemetry_consent": "off",
            "auto_check_updates": true,
            "custom_env": {},
            "favorites": ["neuroimaging"],
            "recent_remote_urls": []
        }"#;
        let parsed: Settings = serde_json::from_str(legacy_json).expect("migrate legacy settings");
        assert_eq!(parsed.default_backend, BackendKind::Docker);
        assert_eq!(parsed.theme, ThemeMode::Dark);
        assert_eq!(parsed.update_channel, None);
        assert_eq!(
            parsed.effective_update_channel(),
            UpdateChannel::default_for_build()
        );
        assert_eq!(parsed.favorites, vec!["neuroimaging"]);

        let mut explicit = parsed;
        explicit.update_channel = Some(UpdateChannel::Stable);
        let round_trip: Settings =
            serde_json::from_str(&serde_json::to_string(&explicit).unwrap()).unwrap();
        assert_eq!(round_trip.update_channel, Some(UpdateChannel::Stable));
        assert_eq!(round_trip.effective_update_channel(), UpdateChannel::Stable);
    }
}
