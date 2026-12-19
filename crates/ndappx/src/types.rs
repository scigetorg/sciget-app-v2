use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize)]
pub struct InfoResponse {
    pub protocol: String,
    pub api_version: u32,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub platform: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub defaults: Option<VmDefaults>,
}

impl InfoResponse {
    pub fn has_capability(&self, name: &str) -> bool {
        self.capabilities.iter().any(|c| c == name)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct VmDefaults {
    pub cpus: Option<u32>,
    pub memory_mib: Option<u32>,
    pub image: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VirtualizationResponse {
    pub accessible: bool,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullRequest {
    pub reference: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl OperationState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OperationArtifact {
    pub label: String,
    pub state: String,
    #[serde(default)]
    pub completed_bytes: u64,
    #[serde(default)]
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OperationProgress {
    /// Kept permissive because Go emits phases beyond the published OpenAPI enum
    /// (e.g. `connecting_cvmfs`, `configuring_graphics`, `starting_jupyter`).
    #[serde(default)]
    pub phase: String,
    #[serde(default)]
    pub completed_bytes: u64,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub rate_bytes_per_sec: Option<u64>,
    #[serde(default)]
    pub eta_seconds: Option<u64>,
    #[serde(default)]
    pub artifacts: Vec<OperationArtifact>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub details: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OperationResponse {
    pub id: String,
    pub state: OperationState,
    #[serde(default)]
    pub resource_id: Option<String>,
    #[serde(default)]
    pub progress: Option<OperationProgress>,
    #[serde(default)]
    pub result: Option<serde_json::Value>,
    #[serde(default)]
    pub error: Option<ApiErrorBody>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HomeConfig {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageConfig {
    pub host_path: String,
    pub create: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShareConfig {
    pub host_path: String,
    pub guest_path: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetworkConfig {
    pub enabled: bool,
    pub allow_internet: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DisplayConfig {
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_acceleration: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CvmfsConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_limit_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JupyterRequestConfig {
    pub host_port: u16,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateVmRequest {
    pub image_id: String,
    pub name: String,
    pub memory_mib: u32,
    pub cpus: u32,
    pub user: String,
    pub home: HomeConfig,
    pub storage: StorageConfig,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<ShareConfig>,
    pub network: NetworkConfig,
    pub display: DisplayConfig,
    pub cvmfs: CvmfsConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jupyter: Option<JupyterRequestConfig>,
    pub boot_timeout_seconds: u32,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VmStatusResponse {
    pub id: String,
    pub state: String,
    #[serde(default)]
    pub glass_open: bool,
    #[serde(default)]
    pub last_error: Option<ApiErrorBody>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GlassRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_if_open: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShutdownRequest {
    pub timeout_seconds: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ShutdownResponse {
    pub state: String,
}
