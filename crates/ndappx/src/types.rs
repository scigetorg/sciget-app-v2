//! OpenAPI v1 wire types aligned 1:1 with `third_party/ndappx/headless.openapi.json`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PlatformInfo {
    pub os: String,
    pub arch: String,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct CapabilitiesInfo {
    pub max_active_vms: u32,
    pub native_glass: bool,
    pub gpu_acceleration: bool,
    #[serde(default)]
    pub glass_focus: bool,
    #[serde(default)]
    pub jupyter_first: bool,
    #[serde(default)]
    pub docker_archive: bool,
    /// Option 5A extension advertised by `NeurodeskAppX` builds supporting `ndappx-glass-v1`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub glass_stream: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct VmDefaults {
    pub image: String,
    pub memory_mib: u32,
    pub cpus: u32,
    pub user: String,
    pub home_mode: String,
    pub storage_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct InfoResponse {
    pub protocol: String,
    pub api_version: u32,
    pub version: String,
    pub state: String,
    pub platform: PlatformInfo,
    pub capabilities: CapabilitiesInfo,
    pub defaults: VmDefaults,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct VirtualizationReason {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct VirtualizationResponse {
    pub supported: bool,
    pub accessible: bool,
    pub backend: String,
    pub reason: Option<VirtualizationReason>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PullRequest {
    pub reference: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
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

/// Immediate 202 response for asynchronous mutations (`#/components/schemas/Acceptance`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct AcceptanceResponse {
    pub operation_id: String,
    pub kind: String,
    pub state: OperationState,
    pub resource_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub details: Option<serde_json::Value>,
    #[serde(default)]
    pub retryable: bool,
}

/// Standard OpenAPI error envelope (`#/components/schemas/ErrorResponse`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ErrorResponse {
    pub error: ApiErrorBody,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OperationArtifact {
    pub artifact_id: String,
    pub kind: String,
    pub name: String,
    pub reference: String,
    pub digest: Option<String>,
    pub state: String,
    pub completed_bytes: u64,
    pub total_bytes: Option<u64>,
    pub rate_bytes_per_second: Option<f64>,
    pub eta_seconds: Option<f64>,
    pub attempt: u32,
    pub error: Option<ApiErrorBody>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OperationProgress {
    pub updated_at: String,
    pub completed_bytes: u64,
    pub total_bytes: Option<u64>,
    pub rate_bytes_per_second: Option<f64>,
    pub eta_seconds: Option<f64>,
    pub planning_complete: bool,
    pub artifacts: Vec<OperationArtifact>,
}

/// Operation status returned by `GET /v1/operations/{operation_id}` (`#/components/schemas/Operation`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct OperationResponse {
    pub operation_id: String,
    pub kind: String,
    pub resource_id: Option<String>,
    pub state: OperationState,
    /// Kept permissive string (spec enum: queued, resolving, downloading, preparing, checking,
    /// booting, desktop_starting, window_opening, stopping, complete + Go extensions).
    pub phase: String,
    pub progress: Option<OperationProgress>,
    pub created_at: String,
    pub finished_at: Option<String>,
    pub result: Option<serde_json::Value>,
    pub error: Option<ApiErrorBody>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VmJupyterResult {
    pub url: String,
    pub token: String,
}

/// Decoded `Operation.result` for `kind == "vm_start"` (`#/components/schemas/VMResult`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VmResult {
    pub vm_id: String,
    pub state: String,
    #[serde(default)]
    pub jupyter: Option<VmJupyterResult>,
    #[serde(default)]
    pub gpu_fallback: Option<ApiErrorBody>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GlassInfo {
    pub glass_id: String,
    pub state: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomeConfig {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    pub host_path: String,
    pub create: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareConfig {
    pub host_path: String,
    pub guest_path: String,
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    pub enabled: bool,
    pub allow_internet: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayConfig {
    pub width: u32,
    pub height: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_acceleration: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CvmfsConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_limit_bytes: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupyterRequestConfig {
    pub host_port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateVmRequest {
    pub image_id: String,
    pub name: String,
    pub memory_mib: u32,
    pub cpus: u32,
    pub user: String,
    pub home: HomeConfig,
    pub storage: StorageConfig,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<ShareConfig>,
    pub network: NetworkConfig,
    pub display: DisplayConfig,
    pub cvmfs: CvmfsConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub jupyter: Option<JupyterRequestConfig>,
    pub boot_timeout_seconds: u32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct VmStatusResponse {
    pub vm_id: String,
    pub name: String,
    pub image_id: String,
    pub state: String,
    pub glass: Option<GlassInfo>,
    pub active_operation_id: Option<String>,
    pub last_error: Option<ApiErrorBody>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GlassRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focus_if_open: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TimeoutRequest {
    pub timeout_seconds: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShutdownResponse {
    pub state: String,
}
