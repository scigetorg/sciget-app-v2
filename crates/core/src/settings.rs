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
            custom_env: BTreeMap::new(),
            favorites: Vec::new(),
            recent_remote_urls: Vec::new(),
        }
    }
}
