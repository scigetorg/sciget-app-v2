use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use thiserror::Error;

use crate::client::{ClientError, NdappxClient};
use crate::readiness::{ReadyConnection, ReadyError, read_ready_from_stream};

const MAX_STDERR_LINES: usize = 200;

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
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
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
                    if let Ok(mut buf) = lines_bg.lock() {
                        if buf.len() >= MAX_STDERR_LINES {
                            buf.pop_front();
                        }
                        buf.push_back(line);
                    }
                }
            })
            .ok();

        let conn = match read_ready_from_stream(stdout, Some(pid)) {
            Ok(c) => c,
            Err(err) => {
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

    pub fn shutdown_gracefully(mut self, timeout_seconds: u32) -> Result<(), SupervisorError> {
        let client = self.client();
        client.shutdown(timeout_seconds)?;
        drop(self._stdin.take());
        let _ = self.child.wait();
        Ok(())
    }
}

impl Drop for NdappxSupervisor {
    fn drop(&mut self) {
        // Closing stdin notifies NeurodeskAppX --headless to run bounded cleanup.
        drop(self._stdin.take());
    }
}
