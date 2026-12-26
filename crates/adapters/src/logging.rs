//! Safe (`#![forbid(unsafe_code)]`) secret redaction, size-rotated application disk logging,
//! and bounded failure-only session snapshot dumps.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use uuid::Uuid;

/// Default maximum size of a single active log file before rotation (5 MiB).
pub const DEFAULT_LOG_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// Default number of rotated backup files retained (`sciget.log.1` .. `sciget.log.5`).
pub const DEFAULT_LOG_MAX_FILES: usize = 5;
/// Maximum number of retained `session-failure-*.log` dumps on disk.
pub const MAX_FAILURE_SNAPSHOTS: usize = 10;
const LOG_CHANNEL_CAPACITY: usize = 2048;

/// Default OS-appropriate application data directory for `org.sciget.desktop`.
pub fn default_app_data_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join("Library/Application Support/org.sciget.desktop");
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return PathBuf::from(local).join("org.sciget.desktop");
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return p.join("sciget-app-v2");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".local/share/sciget-app-v2");
        }
    }
    std::env::temp_dir().join("sciget-app-v2")
}

/// Default directory for rotated Sciget application logs and failure snapshots.
pub fn default_logs_dir() -> PathBuf {
    default_app_data_dir().join("logs")
}

/// Scrubs credentials from log and diagnostic lines BEFORE storing in memory or writing to disk:
/// - `Bearer <value>`
/// - `token=<value>`
/// - JSON string fields keyed `token`, `bearer`, `authorization`, `secret`, `password`, `api_key`
/// - Standalone 64-hex-character Jupyter tokens
pub fn redact_secrets(input: &str) -> String {
    let pass1 = redact_bearer_and_query_tokens(input);
    let pass2 = redact_json_secret_fields(&pass1);
    redact_hex_tokens(&pass2)
}

fn redact_bearer_and_query_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while !rest.is_empty() {
        let lower = rest.to_ascii_lowercase();
        let next_tok = lower.find("token=");
        let next_bearer = lower.find("bearer ");
        match (next_tok, next_bearer) {
            (Some(ti), Some(bi)) if bi < ti => {
                out.push_str(&rest[..bi]);
                out.push_str("Bearer [REDACTED]");
                let after = &rest[bi + 7..];
                let end = after
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '}'))
                    .unwrap_or(after.len());
                rest = &after[end..];
            }
            (Some(ti), _) => {
                out.push_str(&rest[..ti]);
                out.push_str("token=[REDACTED]");
                let after = &rest[ti + 6..];
                let end = after
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, '&' | '#' | '"' | '\'' | ',' | ';' | '}')
                    })
                    .unwrap_or(after.len());
                rest = &after[end..];
            }
            (None, Some(bi)) => {
                out.push_str(&rest[..bi]);
                out.push_str("Bearer [REDACTED]");
                let after = &rest[bi + 7..];
                let end = after
                    .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '}'))
                    .unwrap_or(after.len());
                rest = &after[end..];
            }
            (None, None) => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

const SECRET_JSON_KEYS: &[&str] = &[
    "token",
    "bearer",
    "authorization",
    "secret",
    "password",
    "api_key",
    "apikey",
];

fn redact_json_secret_fields(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'"'
            && let Some(key_end) = find_json_string_end(bytes, i + 1)
        {
            let key = &input[i + 1..key_end];
            let key_lower = key.to_ascii_lowercase();
            if SECRET_JSON_KEYS
                .iter()
                .any(|k| key_lower == *k || key_lower.ends_with(&format!("_{k}")))
            {
                let mut j = key_end + 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b':' {
                    j += 1;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < bytes.len()
                        && bytes[j] == b'"'
                        && let Some(val_end) = find_json_string_end(bytes, j + 1)
                    {
                        out.push_str(&input[i..=j]);
                        out.push_str("[REDACTED]\"");
                        i = val_end + 1;
                        continue;
                    }
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn find_json_string_end(bytes: &[u8], mut i: usize) -> Option<usize> {
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn redact_hex_tokens(input: &str) -> String {
    let mut scrubbed = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_hexdigit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            if i - start == 64 {
                scrubbed.push_str("[REDACTED_HEX_TOKEN]");
            } else {
                scrubbed.push_str(&input[start..i]);
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            scrubbed.push(ch);
            i += ch.len_utf8();
        }
    }
    scrubbed
}

#[derive(Debug)]
enum LogMsg {
    Line(String),
    Flush(mpsc::Sender<()>),
    Shutdown,
}

/// Non-blocking, size-rotated application disk logger backed by a single worker thread.
///
/// Every written line is passed through [`redact_secrets`] before hitting disk.
#[derive(Clone)]
pub struct RotatingLogWriter {
    tx: SyncSender<LogMsg>,
    logs_dir: PathBuf,
    worker: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl fmt::Debug for RotatingLogWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RotatingLogWriter")
            .field("logs_dir", &self.logs_dir)
            .finish_non_exhaustive()
    }
}

impl RotatingLogWriter {
    /// Opens (or creates) `logs_dir/sciget.log` with default 5 MiB × 5 rotation limits.
    pub fn open(logs_dir: PathBuf) -> io::Result<Self> {
        Self::open_with_limits(logs_dir, DEFAULT_LOG_MAX_BYTES, DEFAULT_LOG_MAX_FILES)
    }

    pub fn open_with_limits(
        logs_dir: PathBuf,
        max_bytes: u64,
        max_files: usize,
    ) -> io::Result<Self> {
        if max_bytes == 0 || max_files == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "max_bytes and max_files must be >= 1",
            ));
        }
        ensure_private_dir(&logs_dir)?;
        let file_path = logs_dir.join("sciget.log");
        let (tx, rx) = mpsc::sync_channel::<LogMsg>(LOG_CHANNEL_CAPACITY);
        let worker_path = file_path.clone();
        let handle = thread::Builder::new()
            .name("sciget-disk-log".into())
            .spawn(move || {
                let mut sink = DiskRotatingSink::new(worker_path, max_bytes, max_files);
                while let Ok(msg) = rx.recv() {
                    match msg {
                        LogMsg::Line(line) => sink.append_line(&line),
                        LogMsg::Flush(ack) => {
                            sink.flush();
                            let _ = ack.send(());
                        }
                        LogMsg::Shutdown => {
                            sink.flush();
                            break;
                        }
                    }
                }
            })?;

        Ok(Self {
            tx,
            logs_dir,
            worker: Arc::new(Mutex::new(Some(handle))),
        })
    }

    pub fn logs_dir(&self) -> &Path {
        &self.logs_dir
    }

    /// Enqueues a single redacted log line with a UTC Unix timestamp prefix without blocking UI.
    /// Drops gracefully if the bounded channel is full.
    pub fn write_line(&self, raw_line: &str) {
        let scrubbed = redact_secrets(raw_line).replace(['\r', '\n'], " ");
        let ts = now_unix_secs();
        let formatted = format!("[{ts}] {scrubbed}\n");
        let _ = self.tx.try_send(LogMsg::Line(formatted));
    }

    /// Blocks until all previously enqueued log lines have been flushed to disk.
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.tx.send(LogMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }

    /// Flushes and cleanly joins the background writer thread.
    pub fn shutdown(&self) {
        let _ = self.tx.send(LogMsg::Shutdown);
        if let Ok(mut slot) = self.worker.lock()
            && let Some(handle) = slot.take()
        {
            let _ = handle.join();
        }
    }
}

struct DiskRotatingSink {
    file_path: PathBuf,
    max_bytes: u64,
    max_files: usize,
    current_size: u64,
    file: Option<File>,
}

impl DiskRotatingSink {
    fn new(file_path: PathBuf, max_bytes: u64, max_files: usize) -> Self {
        let current_size = fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);
        let sink = Self {
            file_path,
            max_bytes,
            max_files,
            current_size,
            file: None,
        };
        sink.prune_overflow_backups();
        sink
    }

    fn append_line(&mut self, line: &str) {
        let bytes = line.as_bytes();
        if bytes.is_empty() {
            return;
        }
        if self.current_size > 0 && self.current_size.saturating_add(bytes.len() as u64) > self.max_bytes {
            self.rotate();
        }
        if self.file.is_none() {
            self.file = open_private_append(&self.file_path).ok();
        }
        if let Some(ref mut f) = self.file
            && f.write_all(bytes).is_ok()
        {
            self.current_size = self.current_size.saturating_add(bytes.len() as u64);
            if self.current_size > self.max_bytes {
                self.rotate();
            }
        }
    }

    fn flush(&mut self) {
        if let Some(ref mut f) = self.file {
            let _ = f.flush();
        }
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        PathBuf::from(format!("{}.{index}", self.file_path.display()))
    }

    fn staged_path(&self) -> PathBuf {
        PathBuf::from(format!("{}.rotating", self.file_path.display()))
    }

    fn publish_staged(&self) {
        let _ = fs::remove_file(self.backup_path(self.max_files));
        for index in (1..self.max_files).rev() {
            let src = self.backup_path(index);
            if src.exists() {
                let _ = fs::rename(&src, self.backup_path(index + 1));
            }
        }
        let _ = fs::rename(self.staged_path(), self.backup_path(1));
    }

    fn rotate(&mut self) {
        self.flush();
        self.file = None;
        let staged = self.staged_path();
        if staged.exists() {
            self.publish_staged();
        }
        if self.file_path.exists() && fs::rename(&self.file_path, &staged).is_ok() {
            self.publish_staged();
            self.current_size = 0;
        } else {
            self.current_size = fs::metadata(&self.file_path).map(|m| m.len()).unwrap_or(0);
        }
    }

    fn prune_overflow_backups(&self) {
        let Some(dir) = self.file_path.parent() else {
            return;
        };
        let Some(base) = self.file_path.file_name().and_then(|n| n.to_str()) else {
            return;
        };
        let prefix = format!("{base}.");
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if let Some(suffix) = name_str.strip_prefix(&prefix)
                && let Ok(num) = suffix.parse::<usize>()
                && num > self.max_files
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// Writes a single redacted session-failure snapshot under `logs_dir` and caps retained
/// snapshots at [`MAX_FAILURE_SNAPSHOTS`]. Never logs raw stdout or unredacted stderr.
pub fn write_failure_snapshot(
    logs_dir: &Path,
    app_title: &str,
    error_summary: &str,
    app_logs: &[String],
    stderr_tail: &[String],
    ndappx_log_path: Option<&Path>,
) -> io::Result<PathBuf> {
    ensure_private_dir(logs_dir)?;
    let ts_ms = now_unix_millis();
    let short_id = &Uuid::new_v4().simple().to_string()[..8];
    let path = logs_dir.join(format!("session-failure-{ts_ms}-{short_id}.log"));

    let mut content = String::new();
    content.push_str(&format!(
        "Sciget Session Failure Snapshot\nTimestamp (unix ms): {ts_ms}\nApp: {}\nSummary: {}\n",
        redact_secrets(app_title),
        redact_secrets(error_summary),
    ));
    if let Some(nd_path) = ndappx_log_path {
        content.push_str(&format!("NeurodeskAppX log: {}\n", nd_path.display()));
    }
    if !app_logs.is_empty() {
        content.push_str("\n--- Recent App Logs ---\n");
        for line in app_logs.iter().rev().take(60).rev() {
            content.push_str(&redact_secrets(line));
            content.push('\n');
        }
    }
    if !stderr_tail.is_empty() {
        content.push_str("\n--- NeurodeskAppX Stderr Tail ---\n");
        for line in stderr_tail.iter().rev().take(200).rev() {
            content.push_str(&redact_secrets(line));
            content.push('\n');
        }
    }

    let mut file = open_private_create(&path)?;
    file.write_all(content.as_bytes())?;
    file.flush()?;
    drop(file);

    prune_failure_snapshots(logs_dir, MAX_FAILURE_SNAPSHOTS);
    Ok(path)
}

fn prune_failure_snapshots(logs_dir: &Path, max_keep: usize) {
    let Ok(entries) = fs::read_dir(logs_dir) else {
        return;
    };
    let mut snapshots: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("session-failure-") && n.ends_with(".log"))
        })
        .collect();
    // Filenames embed monotonically increasing unix ms timestamps, so lexicographical sort
    // orders oldest -> newest.
    snapshots.sort();
    if snapshots.len() > max_keep {
        for stale in &snapshots[..snapshots.len() - max_keep] {
            let _ = fs::remove_file(stale);
        }
    }
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn open_private_append(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn open_private_create(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_secrets_scrubs_bearer_query_json_and_hex_tokens() {
        let hex64 = "a".repeat(64);
        let raw = format!(
            "GET http://127.0.0.1:8888/?token=super-secret-123 Authorization: Bearer abc_def-123 {{\"token\":\"43charBearerCredentialXYZ0123456789abcdefgh\",\"api_key\": \"sk-secret\"}} {hex64}"
        );
        let clean = redact_secrets(&raw);
        assert!(!clean.contains("super-secret-123"), "query token leaked: {clean}");
        assert!(!clean.contains("abc_def-123"), "bearer leaked: {clean}");
        assert!(
            !clean.contains("43charBearerCredentialXYZ0123456789abcdefgh"),
            "json token leaked: {clean}"
        );
        assert!(!clean.contains("sk-secret"), "json api_key leaked: {clean}");
        assert!(!clean.contains(&hex64), "64-char hex leaked: {clean}");
        assert!(clean.contains("token=[REDACTED]"));
        assert!(clean.contains("Bearer [REDACTED]"));
        assert!(clean.contains("\"token\":\"[REDACTED]\""));
        assert!(clean.contains("[REDACTED_HEX_TOKEN]"));
    }

    #[test]
    fn rotating_log_writer_redacts_and_rotates_within_retention_limit() {
        let tmp = std::env::temp_dir().join(format!("sciget-log-test-{}", Uuid::new_v4()));
        let writer = RotatingLogWriter::open_with_limits(tmp.clone(), 120, 3).expect("open writer");
        for i in 0..20 {
            writer.write_line(&format!(
                "line-{i} Authorization: Bearer secret-{i} {{\"token\":\"json-secret-{i}\"}}"
            ));
        }
        writer.flush();
        writer.shutdown();

        assert!(tmp.join("sciget.log").exists() || tmp.join("sciget.log.1").exists());
        assert!(!tmp.join("sciget.log.4").exists(), "must enforce max_files=3");
        for entry in fs::read_dir(&tmp).unwrap().flatten() {
            let body = fs::read_to_string(entry.path()).unwrap();
            assert!(!body.contains("secret-"), "bearer secret leaked into {}", entry.path().display());
            assert!(!body.contains("json-secret-"), "json secret leaked into {}", entry.path().display());
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn failure_snapshots_are_redacted_and_capped() {
        let tmp = std::env::temp_dir().join(format!("sciget-snap-test-{}", Uuid::new_v4()));
        let mut last_path = None;
        for i in 0..14 {
            let p = write_failure_snapshot(
                &tmp,
                "Neurodesk",
                &format!("failed attempt {i} token=secret{i}"),
                &[format!("Bearer tok{i}")],
                &[format!("{{\"token\":\"ndappx-secret-{i}\"}}")],
                Some(Path::new("/tmp/ndappx-1.log")),
            )
            .expect("write snapshot");
            last_path = Some(p);
            // Tiny sleep ensures distinct unix-ms prefixes across fast loops.
            thread::sleep(std::time::Duration::from_millis(2));
        }
        let count = fs::read_dir(&tmp)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("session-failure-"))
            })
            .count();
        assert_eq!(count, MAX_FAILURE_SNAPSHOTS);
        let latest = fs::read_to_string(last_path.unwrap()).unwrap();
        assert!(!latest.contains("secret13"));
        assert!(!latest.contains("tok13"));
        assert!(!latest.contains("ndappx-secret-13"));
        assert!(latest.contains("/tmp/ndappx-1.log"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
