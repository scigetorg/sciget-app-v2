//! `NeurodeskAppX --headless` OpenAPI v1 protocol client, child supervisor,
//! and Option 5A embedded Glass framebuffer bridge contract.

pub mod client;
pub mod glass_bridge;
pub mod readiness;
pub mod supervisor;
pub mod types;

pub use client::{ClientError, NdappxClient};
pub use glass_bridge::{
    DirtyRect, GlassBridge, GlassBridgeError, GlassCursor, GlassFrame, GlassInputEvent,
    GlassServerMessage, PixelFormat, RgbaSurface, TcpGlassClient,
};
pub use readiness::{ReadyConnection, ReadyError, parse_ready_line, read_ready_from_stream};
pub use supervisor::{NdappxSupervisor, SpawnConfig, SupervisorError};
pub use types::{
    ApiErrorBody, CreateVmRequest, GlassRequest, InfoResponse, OperationResponse, OperationState,
    PullRequest, ShutdownResponse, VirtualizationResponse, VmStatusResponse,
};
