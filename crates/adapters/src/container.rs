//! Docker & Podman container lifecycle adapter using typed `Command` argv arrays.

use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use sciget_core::container::{ContainerEngine, ContainerLaunchPlan, build_run_args};
use sciget_core::{Availability, BackendKind, BlockCode, JupyterEndpoint, SecretToken};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ContainerError {
    #[error("failed to execute {engine}: {message}")]
    Exec { engine: String, message: String },
    #[error("container exited or failed to start: {0}")]
    LaunchFailed(String),
    #[error("Jupyter did not become ready within {0:?}")]
    JupyterTimeout(Duration),
    #[error("failed to stop container '{container}': {message}")]
    StopFailed { container: String, message: String },
}

/// Probes whether Docker or Podman is installed and its daemon is reachable.
pub fn probe_container_engine(kind: BackendKind) -> Availability {
    let bin = match kind {
        BackendKind::Docker => "docker",
        BackendKind::Podman => "podman",
        BackendKind::BuiltinVm => {
            return Availability::Blocked {
                code: BlockCode::VirtualizationUnavailable,
                hint: "Probe Built-in VM via NeurodeskAppX --headless /v1/virtualization".into(),
            };
        }
    };
    match Command::new(bin).arg("info").output() {
        Ok(out) if out.status.success() => Availability::Ready,
        Ok(_) => Availability::Blocked {
            code: BlockCode::DaemonNotRunning,
            hint: format!("{bin} is installed but its daemon is not reachable"),
        },
        Err(_) => Availability::Blocked {
            code: BlockCode::EngineMissing,
            hint: format!("Install {bin} or switch to Built-in VM"),
        },
    }
}

/// Detects whether other users already have `neurodesktop-*` containers on this host,
/// preserving `sciget-app`'s shared-host MAC/IP compatibility rule for MATLAB activations.
pub fn detect_shared_host(engine: ContainerEngine, own_container_name: &str) -> bool {
    let Ok(out) = Command::new(engine.executable())
        .args(["ps", "-a", "--format", "{{.Names}}"])
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    stdout.lines().any(|name| {
        let trimmed = name.trim();
        trimmed != own_container_name && trimmed.starts_with("neurodesktop-")
    })
}

/// Starts a container using `sciget-core`'s shell-free argv builder and returns its container ID.
pub fn start_container(plan: &ContainerLaunchPlan) -> Result<String, ContainerError> {
    let cmd_spec = build_run_args(plan);
    let out = Command::new(&cmd_spec.program)
        .args(&cmd_spec.args)
        .output()
        .map_err(|e| ContainerError::Exec {
            engine: cmd_spec.program.clone(),
            message: e.to_string(),
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(ContainerError::LaunchFailed(stderr));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Stops only a container verified to carry this session's ownership label.
pub fn stop_owned_container(
    engine: ContainerEngine,
    session_id: &str,
    timeout_seconds: u32,
) -> Result<(), ContainerError> {
    let filter = format!("label=org.sciget.session={session_id}");
    let listed = Command::new(engine.executable())
        .args(["ps", "-aq", "--filter", &filter])
        .output()
        .map_err(|e| ContainerError::Exec {
            engine: engine.executable().into(),
            message: e.to_string(),
        })?;
    let ids: Vec<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    for id in ids {
        let out = Command::new(engine.executable())
            .args(["stop", "-t", &timeout_seconds.to_string(), &id])
            .output()
            .map_err(|e| ContainerError::Exec {
                engine: engine.executable().into(),
                message: e.to_string(),
            })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            if !stderr.contains("No such container") {
                return Err(ContainerError::StopFailed {
                    container: id,
                    message: stderr,
                });
            }
        }
    }
    Ok(())
}

/// Polls loopback Jupyter `/api/status` with bearer token until reachable or deadline expires.
pub fn wait_for_jupyter_ready(
    host_port: u16,
    token: &SecretToken,
    deadline: Duration,
    poll_interval: Duration,
) -> Result<JupyterEndpoint, ContainerError> {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let status_url = format!("http://127.0.0.1:{host_port}/api/status");
    let auth_header = format!("token {}", token.expose());
    let started = Instant::now();

    loop {
        if let Ok(resp) = agent
            .get(&status_url)
            .header("Authorization", &auth_header)
            .call()
            && resp.status().as_u16() == 200
        {
            let base_url = format!("http://127.0.0.1:{host_port}/lab");
            let auth_url = SecretToken::new(format!("{base_url}?token={}", token.expose()))
                .expect("non-empty auth url");
            return Ok(JupyterEndpoint {
                base_url,
                auth_url,
                token: token.clone(),
            });
        }
        if started.elapsed() >= deadline {
            return Err(ContainerError::JupyterTimeout(deadline));
        }
        thread::sleep(poll_interval);
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;

    #[test]
    fn jupyter_readiness_poller_succeeds_against_loopback_probe() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let n = sock.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(
                req.to_ascii_lowercase()
                    .contains("authorization: token test-jup-tok"),
                "unexpected request: {req}"
            );
            let body = r#"{"started":"2026-12-19T00:00:00Z"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).unwrap();
        });

        let tok = SecretToken::new("test-jup-tok").unwrap();
        let endpoint = wait_for_jupyter_ready(
            port,
            &tok,
            Duration::from_secs(2),
            Duration::from_millis(10),
        )
        .unwrap();
        assert_eq!(endpoint.base_url, format!("http://127.0.0.1:{port}/lab"));
        handle.join().unwrap();
    }
}
