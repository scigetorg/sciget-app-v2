use std::collections::VecDeque;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::client::{ClientError, NdappxClient};
use crate::readiness::{
    DEFAULT_READY_TIMEOUT, ReadyConnection, ReadyError, read_ready_from_stream_timeout,
};

const MAX_STDERR_LINES: usize = 200;
const MAX_STDERR_LINE_BYTES: usize = 16 * 1024;
const DEFAULT_EXIT_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum SupervisorError {
    #[error("cache directory must be an absolute path: {0}")]
    RelativeCacheDir(PathBuf),
    #[error("failed to spawn NeurodeskAppX: {0}")]
    Spawn(String),
    #[error("ready handshake failed: {0}")]
    Readiness(#[from] ReadyError),
    #[error("client error: {0}")]
    Client(#[from] ClientError),
}

#[derive(Debug, Clone)]
pub struct SpawnConfig {
    pub executable: PathBuf,
    pub cache_dir: PathBuf,
    pub extra_args: Vec<String>,
    /// Optional environment variables passed exclusively to the child process.
    pub env: Vec<(String, String)>,
    /// Maximum time to wait for the stdout JSON readiness record (defaults to 30 s when `None`).
    pub ready_timeout: Option<Duration>,
}

/// Owns one `NeurodeskAppX --headless` child process, keeping stdin open so
/// unexpected parent exit triggers CrumbleCracker's bounded cleanup.
#[derive(Debug)]
pub struct NdappxSupervisor {
    child: Child,
    _stdin: Option<ChildStdin>,
    conn: ReadyConnection,
    stderr_lines: Arc<Mutex<VecDeque<String>>>,
    log_path: Arc<Mutex<Option<PathBuf>>>,
}

impl NdappxSupervisor {
    pub fn spawn(config: &SpawnConfig) -> Result<Self, SupervisorError> {
        if !config.cache_dir.is_absolute() {
            return Err(SupervisorError::RelativeCacheDir(config.cache_dir.clone()));
        }

        let mut cmd = Command::new(&config.executable);
        cmd.arg("--headless")
            .arg("--cache-dir")
            .arg(&config.cache_dir)
            .args(&config.extra_args)
            .envs(config.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| SupervisorError::Spawn(e.to_string()))?;
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SupervisorError::Spawn("missing stdout pipe".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| SupervisorError::Spawn("missing stderr pipe".into()))?;

        let stderr_lines = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));
        let log_path = Arc::new(Mutex::new(None));
        let lines_bg = Arc::clone(&stderr_lines);
        let log_bg = Arc::clone(&log_path);

        thread::Builder::new()
            .name("ndappx-stderr".into())
            .spawn(move || {
                drain_stderr_lossy(stderr, &lines_bg, &log_bg);
            })
            .ok();

        let timeout = config.ready_timeout.unwrap_or(DEFAULT_READY_TIMEOUT);
        let conn = match read_ready_from_stream_timeout(stdout, Some(pid), timeout) {
            Ok(c) => c,
            Err(err) => {
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
                return Err(SupervisorError::Readiness(err));
            }
        };

        Ok(Self {
            child,
            _stdin: stdin,
            conn,
            stderr_lines,
            log_path,
        })
    }

    pub fn client(&self) -> NdappxClient {
        NdappxClient::new(self.conn.clone())
    }

    pub fn client_with_poll_interval(&self, interval: Duration) -> NdappxClient {
        NdappxClient::with_poll_interval(self.conn.clone(), interval)
    }

    pub fn connection(&self) -> &ReadyConnection {
        &self.conn
    }

    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr_lines
            .lock()
            .map(|b| b.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn log_file_path(&self) -> Option<PathBuf> {
        self.log_path.lock().ok().and_then(|p| p.clone())
    }

    pub fn try_exit_status(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    pub fn shutdown_gracefully(self, timeout_seconds: u32) -> Result<(), SupervisorError> {
        let client = self.client();
        client.shutdown(timeout_seconds)?;
        self.finish_after_shutdown();
        Ok(())
    }

    /// Closes stdin and waits up to 5 seconds for child exit before forcing termination,
    /// preventing a hung child from wedging the UI in `Stopping`.
    pub fn finish_after_shutdown(self) {
        self.finish_after_shutdown_bounded(DEFAULT_EXIT_WAIT);
    }

    pub fn finish_after_shutdown_bounded(mut self, max_wait: Duration) {
        drop(self._stdin.take());
        let deadline = Instant::now() + max_wait;
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return;
                }
                Ok(None) => thread::sleep(Duration::from_millis(25)),
            }
        }
    }
}

impl Drop for NdappxSupervisor {
    fn drop(&mut self) {
        // Closing stdin notifies NeurodeskAppX --headless to run bounded cleanup.
        drop(self._stdin.take());
    }
}

/// Drains a child's stderr in fixed-size chunks with lossy UTF-8 decoding and a strict
/// `MAX_STDERR_LINE_BYTES` memory ceiling per line: excess bytes on an oversized or newline-free
/// line are discarded while continuing to drain the pipe so the child never hits SIGPIPE and
/// memory stays strictly bounded.
fn drain_stderr_lossy<R: Read>(
    mut stderr: R,
    lines_bg: &Arc<Mutex<VecDeque<String>>>,
    log_bg: &Arc<Mutex<Option<PathBuf>>>,
) {
    let mut chunk = [0u8; 4096];
    let mut raw: Vec<u8> = Vec::with_capacity(1024);
    let mut truncated = false;

    let push_completed_line = |buf: &mut Vec<u8>, was_truncated: &mut bool| {
        if !*was_truncated {
            while matches!(buf.last(), Some(b'\r')) {
                buf.pop();
            }
        }
        let mut line = String::from_utf8_lossy(buf).into_owned();
        if *was_truncated {
            line.push_str(" …[truncated]");
        }
        buf.clear();
        *was_truncated = false;

        if line.contains("ndappx-") && line.ends_with(".log") {
            let candidate = line
                .split_whitespace()
                .find(|tok| tok.contains("ndappx-") && tok.ends_with(".log"));
            if let Some(p) = candidate
                && let Ok(mut slot) = log_bg.lock()
            {
                *slot = Some(PathBuf::from(p));
            }
        }
        if let Ok(mut lines) = lines_bg.lock() {
            if lines.len() >= MAX_STDERR_LINES {
                lines.pop_front();
            }
            lines.push_back(line);
        }
    };

    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => {
                if !raw.is_empty() || truncated {
                    push_completed_line(&mut raw, &mut truncated);
                }
                break;
            }
            Ok(n) => {
                let mut slice = &chunk[..n];
                while let Some(nl) = slice.iter().position(|&b| b == b'\n') {
                    let seg = &slice[..nl];
                    let remaining = MAX_STDERR_LINE_BYTES.saturating_sub(raw.len());
                    if seg.len() <= remaining {
                        raw.extend_from_slice(seg);
                    } else {
                        raw.extend_from_slice(&seg[..remaining]);
                        truncated = true;
                    }
                    push_completed_line(&mut raw, &mut truncated);
                    slice = &slice[nl + 1..];
                }
                if !slice.is_empty() {
                    let remaining = MAX_STDERR_LINE_BYTES.saturating_sub(raw.len());
                    if slice.len() <= remaining {
                        raw.extend_from_slice(slice);
                    } else {
                        raw.extend_from_slice(&slice[..remaining]);
                        truncated = true;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_stderr_lossy_survives_invalid_utf8_and_extracts_log_path() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"first line\n");
        bytes.extend_from_slice(&[0xff, 0xfe, b' ', b'b', b'a', b'd', b'\n']);
        bytes.extend_from_slice(b"writing log to /tmp/ndappx-1234.log\n");

        let lines = Arc::new(Mutex::new(VecDeque::new()));
        let log_path = Arc::new(Mutex::new(None));
        drain_stderr_lossy(bytes.as_slice(), &lines, &log_path);

        let collected: Vec<String> = lines.lock().unwrap().iter().cloned().collect();
        assert_eq!(collected.len(), 3);
        assert_eq!(collected[0], "first line");
        assert!(collected[1].contains("bad"));
        assert_eq!(
            log_path.lock().unwrap().as_deref(),
            Some(std::path::Path::new("/tmp/ndappx-1234.log"))
        );
    }

    #[test]
    fn drain_stderr_lossy_bounds_oversized_newline_free_stream_and_keeps_draining() {
        let mut bytes = vec![b'A'; 200 * 1024];
        bytes.push(b'\n');
        bytes.extend_from_slice(b"after oversized line\n");

        let lines = Arc::new(Mutex::new(VecDeque::new()));
        let log_path = Arc::new(Mutex::new(None));
        drain_stderr_lossy(bytes.as_slice(), &lines, &log_path);

        let collected: Vec<String> = lines.lock().unwrap().iter().cloned().collect();
        assert_eq!(collected.len(), 2);
        assert!(collected[0].ends_with(" …[truncated]"));
        assert!(collected[0].len() <= MAX_STDERR_LINE_BYTES + 32);
        assert_eq!(collected[1], "after oversized line");
    }
}
