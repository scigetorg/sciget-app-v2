use std::path::PathBuf;

use sciget_ndappx::{NdappxSupervisor, PullRequest, SpawnConfig};

#[test]
fn t1_supervisor_spawns_fake_child_parses_fragmented_ready_and_shuts_down() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_fake-ndappx"));
    let cache_dir = std::env::temp_dir().join("sciget-app-v2-fake-cache");
    std::fs::create_dir_all(&cache_dir).unwrap();

    let sup = NdappxSupervisor::spawn(&SpawnConfig {
        executable: bin,
        cache_dir,
        extra_args: Vec::new(),
        env: Vec::new(),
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
            refresh: None,
        })
        .expect("POST /v1/images/pull");
    assert_eq!(op.id, "op_pull_1");

    // Verify shutdown closes cleanly with exit 0.
    sup.shutdown_gracefully(30).expect("graceful shutdown");
}

#[test]
fn t1_supervisor_rejects_relative_cache_dir() {
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_fake-ndappx"));
    let err = NdappxSupervisor::spawn(&SpawnConfig {
        executable: bin,
        cache_dir: PathBuf::from("relative/cache"),
        extra_args: Vec::new(),
        env: Vec::new(),
    })
    .unwrap_err();
    assert!(err.to_string().contains("absolute path"));
}
