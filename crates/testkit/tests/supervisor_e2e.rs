use std::path::PathBuf;
use std::time::Duration;

use sciget_ndappx::{NdappxSupervisor, PullRequest, ReadyError, SpawnConfig, SupervisorError};

#[test]
fn t1_supervisor_spawns_fake_child_parses_fragmented_ready_and_shuts_down() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_fake-ndappx"));
    let cache_dir = std::env::temp_dir().join(format!(
        "sciget-app-v2-fake-cache-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&cache_dir).unwrap();

    let sup = NdappxSupervisor::spawn(&SpawnConfig {
        executable: bin,
        cache_dir: cache_dir.clone(),
        extra_args: Vec::new(),
        env: Vec::new(),
        ready_timeout: Some(Duration::from_secs(10)),
    })
    .expect("spawn fake-ndappx");

    let client = sup.client();
    let info = client.info().expect("GET /v1/info");
    assert_eq!(info.protocol, "ndappx");
    assert_eq!(info.api_version, 1);

    let virt = client.virtualization().expect("GET /v1/virtualization");
    assert!(virt.accessible);

    let op = client
        .pull_image(&PullRequest {
            reference: "ghcr.io/neurodesk/neurodesktop:latest".into(),
            policy: None,
            platform: None,
            timeout_seconds: None,
        })
        .expect("POST /v1/images/pull");
    assert_eq!(op.operation_id, "op_pull_1");

    // Verify shutdown closes cleanly with exit 0.
    sup.shutdown_gracefully(30).expect("graceful shutdown");
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn t1_supervisor_times_out_when_child_stalls_before_ready() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_fake-ndappx"));
    let cache_dir = std::env::temp_dir().join(format!(
        "sciget-app-v2-stall-cache-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&cache_dir).unwrap();

    let err = NdappxSupervisor::spawn(&SpawnConfig {
        executable: bin,
        cache_dir: cache_dir.clone(),
        extra_args: Vec::new(),
        env: vec![("FAKE_NDAPPX_SCENARIO".into(), "stall_ready".into())],
        ready_timeout: Some(Duration::from_millis(150)),
    })
    .unwrap_err();
    assert!(
        matches!(err, SupervisorError::Readiness(ReadyError::Timeout(_))),
        "expected ReadyError::Timeout, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[test]
fn t1_supervisor_rejects_relative_cache_dir() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_fake-ndappx"));
    let err = NdappxSupervisor::spawn(&SpawnConfig {
        executable: bin,
        cache_dir: PathBuf::from("relative/cache"),
        extra_args: Vec::new(),
        env: Vec::new(),
        ready_timeout: Some(Duration::from_secs(5)),
    })
    .unwrap_err();
    assert!(err.to_string().contains("absolute path"));
}
