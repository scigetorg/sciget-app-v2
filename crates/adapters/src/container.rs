//! Docker & Podman container lifecycle adapter using typed `Command` argv arrays.

use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use sciget_core::container::{
    ContainerEngine, ContainerLaunchPlan, JUPYTER_TOKEN_ENV, build_run_args,
};
use sciget_core::{Availability, BackendKind, BlockCode, JupyterEndpoint, SecretToken};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ContainerError {
    #[error("failed to execute {engine}: {message}")]
    Exec { engine: String, message: String },
    #[error("image download failed: {0}")]
    PullFailed(String),
    #[error("container exited or failed to start: {0}")]
    LaunchFailed(String),
    #[error("Jupyter did not become ready within {0:?}")]
    JupyterTimeout(Duration),
    #[error("failed to stop container '{container}': {message}")]
    StopFailed { container: String, message: String },
}

/// Longest time an engine may take to answer `info` before it is reported as not reachable.
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(25);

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
    let mut command = Command::new(bin);
    command.arg("info");
    probe_engine_command(bin, command, PROBE_TIMEOUT)
}

fn probe_engine_command(bin: &str, command: Command, timeout: Duration) -> Availability {
    match status_within(command, timeout) {
        Ok(Some(status)) if status.success() => Availability::Ready,
        Ok(Some(_)) => Availability::Blocked {
            code: BlockCode::DaemonNotRunning,
            hint: format!("{bin} is installed but its daemon is not reachable"),
        },
        Ok(None) => Availability::Blocked {
            code: BlockCode::DaemonNotRunning,
            hint: format!(
                "{bin} is installed but did not respond within {} seconds",
                timeout.as_secs()
            ),
        },
        Err(_) => Availability::Blocked {
            code: BlockCode::EngineMissing,
            hint: format!("Install {bin} or switch to Built-in VM"),
        },
    }
}

/// Runs `command` with its output discarded. Returns `None` if it outlives `timeout`, in which
/// case it is killed.
fn status_within(mut command: Command, timeout: Duration) -> std::io::Result<Option<ExitStatus>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            // Reap in the background: a process stuck in the kernel may not exit right away.
            thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(None);
        }
        thread::sleep(PROBE_POLL_INTERVAL);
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

/// Engine output that a failed pull shows. The reason comes last.
const MAX_ERROR_LINES: usize = 20;

/// Layers of a running `docker pull` or `podman pull`. Neither reports bytes without a terminal.
#[derive(Debug, Default)]
struct PullLayers(BTreeMap<String, bool>);

impl PullLayers {
    /// Returns whether `line` is about a layer.
    fn update(&mut self, line: &str) -> bool {
        if let Some(blob) = line.strip_prefix("Copying blob ") {
            let id = blob.split_whitespace().next().unwrap_or(blob);
            self.0.entry(id.to_owned()).or_insert(false);
            return true;
        }
        let Some((id, status)) = line.split_once(": ") else {
            return false;
        };
        if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let received = matches!(
            status,
            "Download complete" | "Pull complete" | "Already exists"
        );
        *self.0.entry(id.to_owned()).or_default() |= received;
        true
    }

    fn summary(&self, engine: ContainerEngine) -> String {
        let total = self.0.len();
        match engine {
            ContainerEngine::Docker => {
                let received = self.0.values().filter(|r| **r).count();
                format!("{received} of {total} layers downloaded")
            }
            // Podman only names each layer when it starts.
            ContainerEngine::Podman => format!("{total} layers"),
        }
    }
}

/// Downloads `image`, reporting each layer change, and ends the engine's pull on cancel.
/// Returns `false` when cancelled.
pub fn pull_container_image(
    engine: ContainerEngine,
    image: &str,
    is_cancelled: impl Fn() -> bool,
    on_progress: impl FnMut(String),
) -> Result<bool, ContainerError> {
    let mut command = Command::new(engine.executable());
    command.args(["pull", image]);
    run_pull(engine, command, is_cancelled, on_progress)
}

fn run_pull(
    engine: ContainerEngine,
    mut command: Command,
    is_cancelled: impl Fn() -> bool,
    mut on_progress: impl FnMut(String),
) -> Result<bool, ContainerError> {
    let exec_error = |e: std::io::Error| ContainerError::Exec {
        engine: engine.executable().into(),
        message: e.to_string(),
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(exec_error)?;

    let (tx, lines) = mpsc::channel();
    let streams: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|s| Box::new(s) as _),
        child.stderr.take().map(|s| Box::new(s) as _),
    ];
    for stream in streams.into_iter().flatten() {
        let tx = tx.clone();
        thread::spawn(move || {
            for line in BufReader::new(stream).split(b'\n').map_while(Result::ok) {
                let _ = tx.send(String::from_utf8_lossy(&line).trim_end().to_owned());
            }
        });
    }
    drop(tx);

    let mut layers = PullLayers::default();
    let mut other_output = VecDeque::new();
    loop {
        if is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        match lines.recv_timeout(Duration::from_millis(100)) {
            Ok(line) if layers.update(&line) => on_progress(layers.summary(engine)),
            Ok(line) => {
                if other_output.len() == MAX_ERROR_LINES {
                    other_output.pop_front();
                }
                other_output.push_back(line);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    let status = child.wait().map_err(exec_error)?;
    if status.success() {
        return Ok(true);
    }
    if other_output.is_empty() {
        other_output.push_back(format!("{} pull exited with {status}", engine.executable()));
    }
    Err(ContainerError::PullFailed(
        Vec::from(other_output).join("\n"),
    ))
}

/// Builds the engine's `run` command. The Jupyter token travels in the process environment, which
/// the bare `-e JUPYTER_TOKEN` argument forwards into the container.
fn run_command(plan: &ContainerLaunchPlan) -> Command {
    let cmd_spec = build_run_args(plan);
    let mut command = Command::new(&cmd_spec.program);
    command
        .args(&cmd_spec.args)
        .env(JUPYTER_TOKEN_ENV, &plan.jupyter_token);
    command
}

/// Starts a container using `sciget-core`'s shell-free argv builder and returns its container ID.
pub fn start_container(plan: &ContainerLaunchPlan) -> Result<String, ContainerError> {
    let out = run_command(plan)
        .output()
        .map_err(|e| ContainerError::Exec {
            engine: plan.engine.executable().into(),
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

    use sciget_core::settings::CvmfsMode;

    use super::*;

    #[test]
    fn run_command_supplies_the_token_through_the_environment() {
        let plan = ContainerLaunchPlan {
            engine: ContainerEngine::Docker,
            session_id: "sess-1".into(),
            container_name: "neurodesktop-1000".into(),
            image: "docker.io/vnmd/neurodesktop:2026-09-23".into(),
            version: "2026-09-23".into(),
            host_port: 18888,
            home_volume: "neurodesk-home".into(),
            storage_host_path: "/home/user/storage".into(),
            storage_mount_name: "neurodesktop-storage".into(),
            extra_data_host_path: None,
            cvmfs_mode: CvmfsMode::Stream,
            shared_host: false,
            user_key: "1000".into(),
            host_uid: None,
            host_gid: None,
            jupyter_token: "session-token-value".into(),
            extra_env: BTreeMap::new(),
        };
        let command = run_command(&plan);
        let args: Vec<_> = command.get_args().filter_map(|a| a.to_str()).collect();
        assert!(args.windows(2).any(|w| w == ["-e", "JUPYTER_TOKEN"]));
        assert!(!args.iter().any(|a| a.contains("session-token-value")));
        let token = command
            .get_envs()
            .find(|(key, _)| *key == "JUPYTER_TOKEN")
            .and_then(|(_, value)| value);
        assert_eq!(token, Some("session-token-value".as_ref()));
    }

    #[cfg(unix)]
    #[test]
    fn engine_probe_maps_exit_status_and_is_bounded() {
        let probe = |script: &str, timeout| {
            probe_engine_command("docker", pull_script(script), timeout)
        };
        let blocked_as_not_running = |availability: &Availability| {
            matches!(
                availability,
                Availability::Blocked {
                    code: BlockCode::DaemonNotRunning,
                    ..
                }
            )
        };
        let long = Duration::from_secs(30);
        assert!(matches!(probe("exit 0", long), Availability::Ready));
        assert!(blocked_as_not_running(&probe("exit 1", long)));

        let started = Instant::now();
        let stalled = probe("exec sleep 30", Duration::from_millis(200));
        assert!(blocked_as_not_running(&stalled));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn engine_probe_reports_a_missing_executable() {
        let missing = "sciget-test-engine-that-does-not-exist";
        assert!(matches!(
            probe_engine_command(missing, Command::new(missing), Duration::from_secs(5)),
            Availability::Blocked {
                code: BlockCode::EngineMissing,
                ..
            }
        ));
    }

    #[cfg(unix)]
    fn pull_script(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(unix)]
    #[test]
    fn pull_reports_layers_while_it_runs() {
        let mut seen = Vec::new();
        let done = run_pull(
            ContainerEngine::Docker,
            pull_script(
                "echo 'fa1d4b5efb45: Pulling fs layer'; echo '08fa60d06373: Pulling fs layer'; \
                 echo 'fa1d4b5efb45: Download complete'",
            ),
            || false,
            |p| seen.push(p),
        );
        assert!(done.unwrap());
        assert_eq!(seen.last().unwrap(), "1 of 2 layers downloaded");
    }

    #[cfg(unix)]
    #[test]
    fn pull_failure_carries_the_engine_error() {
        let err = run_pull(
            ContainerEngine::Podman,
            pull_script(
                "echo 'Copying blob sha256:ab'; printf 'caf\\351: no space left\\n' >&2; exit 125",
            ),
            || false,
            |_| {},
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "image download failed: caf\u{fffd}: no space left"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_ends_the_engine_process() {
        let started = Instant::now();
        let pid = std::cell::RefCell::new(String::new());
        let done = run_pull(
            ContainerEngine::Podman,
            pull_script("echo \"Copying blob $$\"; exec sleep 30"),
            || !pid.borrow().is_empty(),
            |_| *pid.borrow_mut() = "seen".into(),
        );
        assert!(!done.unwrap());
        assert!(started.elapsed() < Duration::from_secs(10));
    }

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
