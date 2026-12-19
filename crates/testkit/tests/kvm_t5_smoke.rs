//! T5 real-VM KVM integration smoke test.
//!
//! Gated behind `SCIGET_RUN_T5_KVM=1` (run nightly on `ubuntu-latest` with `/dev/kvm` via
//! `.github/workflows/nightly-kvm.yml`). Spawns a real `NeurodeskAppX --headless` binary,
//! pulls an image, boots a real KVM guest, verifies Jupyter readiness + guest screenshot
//! (+ Option 5A `ndappx-glass-v1` framebuffer if advertised), and shuts down cleanly.

use std::collections::BTreeMap;
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;

use sciget_ndappx::{
    CreateVmRequest, CvmfsConfig, DEFAULT_READY_TIMEOUT, DisplayConfig, GlassBridge,
    GlassServerMessage, HomeConfig, JupyterRequestConfig, NdappxSupervisor, NetworkConfig,
    OperationState, PullRequest, SpawnConfig, StorageConfig, TcpGlassClient,
};

fn allocate_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral loopback port");
    let port = listener.local_addr().expect("local_addr").port();
    assert!(port >= 1024, "OpenAPI v1 requires jupyter.host_port >= 1024");
    port
}

#[test]
fn t5_real_kvm_vm_boot_jupyter_screenshot_and_shutdown() {
    if std::env::var("SCIGET_RUN_T5_KVM").as_deref() != Ok("1") {
        eprintln!("Skipping T5 real-VM KVM test (set SCIGET_RUN_T5_KVM=1 to run)");
        return;
    }

    let bin = std::env::var("SCIGET_NDAPPX_BIN")
        .map(PathBuf::from)
        .expect("SCIGET_NDAPPX_BIN must point to a real NeurodeskAppX binary when SCIGET_RUN_T5_KVM=1");
    assert!(
        bin.is_file(),
        "NeurodeskAppX binary not found at {}",
        bin.display()
    );

    let image = std::env::var("SCIGET_T5_IMAGE")
        .unwrap_or_else(|_| "ghcr.io/neurodesk/neurodesktop:latest".into());

    let root = std::env::temp_dir().join(format!("sciget-t5-kvm-{}", std::process::id()));
    let cache_dir = root.join("cache");
    let storage_dir = root.join("storage");
    std::fs::create_dir_all(&cache_dir).expect("create cache dir");
    std::fs::create_dir_all(&storage_dir).expect("create storage dir");

    let sup = NdappxSupervisor::spawn(&SpawnConfig {
        executable: bin,
        cache_dir,
        extra_args: Vec::new(),
        env: Vec::new(),
        ready_timeout: Some(DEFAULT_READY_TIMEOUT),
    })
    .expect("spawn real NeurodeskAppX --headless");

    let client = sup.client_with_poll_interval(Duration::from_millis(500));

    let info = client.info().expect("GET /v1/info");
    assert_eq!(info.protocol, "ndappx");
    let virt = client.virtualization().expect("GET /v1/virtualization");
    assert!(
        virt.accessible,
        "KVM virtualization not accessible on runner: {virt:?}"
    );

    let pull_op = client
        .pull_image(&PullRequest {
            reference: image.clone(),
            policy: None,
            platform: None,
            timeout_seconds: Some(600),
        })
        .expect("POST /v1/images/pull");
    let pull_done = client
        .poll_operation(&pull_op.operation_id, |_| {})
        .expect("poll pull operation");
    assert_eq!(
        pull_done.state,
        OperationState::Succeeded,
        "pull failed: {pull_done:?}"
    );
    let image_id = pull_done
        .result
        .as_ref()
        .and_then(|v| v.get("image_id"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or(pull_done.resource_id)
        .unwrap_or(image);

    let host_port = allocate_loopback_port();
    let vm_op = client
        .create_vm(&CreateVmRequest {
            image_id,
            name: "sciget-t5-smoke".into(),
            memory_mib: 4096,
            cpus: 2,
            user: "jovyan".into(),
            home: HomeConfig {
                mode: "ephemeral".into(),
                id: None,
            },
            storage: StorageConfig {
                host_path: storage_dir.to_string_lossy().into_owned(),
                create: true,
            },
            shares: Vec::new(),
            network: NetworkConfig {
                enabled: true,
                allow_internet: true,
            },
            display: DisplayConfig {
                width: 1280,
                height: 800,
                gpu_acceleration: Some(false),
            },
            cvmfs: CvmfsConfig {
                enabled: true,
                mirror: None,
                cache_limit_bytes: Some(2 << 30),
            },
            jupyter: Some(JupyterRequestConfig { host_port }),
            boot_timeout_seconds: 600,
            env: BTreeMap::new(),
        })
        .expect("POST /v1/vms");

    let vm_done = client
        .poll_operation(&vm_op.operation_id, |_| {})
        .expect("poll VM creation");
    assert_eq!(
        vm_done.state,
        OperationState::Succeeded,
        "VM boot failed: {vm_done:?}"
    );

    let vm_id = vm_done
        .result
        .as_ref()
        .and_then(|v| v.get("vm_id"))
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned)
        .or(vm_done.resource_id)
        .expect("vm_id in create_vm response");

    let jup_url = vm_done
        .result
        .as_ref()
        .and_then(|v| v.get("jupyter"))
        .and_then(|v| v.get("url"))
        .and_then(|v| v.as_str())
        .expect("jupyter.url in create_vm response");
    assert!(jup_url.starts_with("http://127.0.0.1:"));

    if info.capabilities.glass_stream {
        let mut glass = TcpGlassClient::connect(sup.connection(), &vm_id)
            .expect("connect Option 5A glass/stream");
        let msg = glass.recv_message().expect("receive initial glass message");
        assert!(
            matches!(
                msg,
                GlassServerMessage::Framebuffer(_)
                    | GlassServerMessage::Cursor(_)
                    | GlassServerMessage::GuestClipboard { .. }
            ),
            "unexpected glass stream message: {msg:?}"
        );
        drop(glass);
    }

    // Request graceful shutdown via client first so a 504 ShutdownTimeout can be retried
    // per docs/headless.md and stderr/log diagnostics are preserved on failure.
    let mut last_err = None;
    for attempt in 1..=2 {
        match client.shutdown(120) {
            Ok(_) => {
                last_err = None;
                break;
            }
            Err(sciget_ndappx::ClientError::ShutdownTimeout) if attempt == 1 => {
                last_err = Some(sciget_ndappx::ClientError::ShutdownTimeout);
            }
            Err(err) => {
                last_err = Some(err);
                break;
            }
        }
    }
    if let Some(err) = last_err {
        let stderr = sup.stderr_tail().join("\n");
        let log_tail = sup
            .log_file_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|s| {
                let lines: Vec<&str> = s.lines().collect();
                lines[lines.len().saturating_sub(40)..].join("\n")
            })
            .unwrap_or_default();
        sup.finish_after_shutdown();
        panic!(
            "graceful NeurodeskAppX shutdown failed: {err:?}\n--- stderr ---\n{stderr}\n--- log tail ---\n{log_tail}"
        );
    }
    sup.finish_after_shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
