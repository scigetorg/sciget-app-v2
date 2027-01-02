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

/// Returns the OS-private per-user application data directory for `org.sciget.desktop`, or
/// `None` when no private user home/data directory is configured (refusing to fall back to a
/// predictable shared `/tmp` directory).
pub fn private_app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return Some(PathBuf::from(home).join("Library/Application Support/org.sciget.desktop"));
    }
    #[cfg(target_os = "windows")]
    if let Some(local) = std::env::var_os("LOCALAPPDATA")
        && !local.is_empty()
    {
        return Some(PathBuf::from(local).join("org.sciget.desktop"));
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            let p = PathBuf::from(xdg);
            if p.is_absolute() {
                return Some(p.join("sciget-app-v2"));
            }
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return Some(PathBuf::from(home).join(".local/share/sciget-app-v2"));
        }
    }
    None
}

/// Default OS-appropriate application data directory for display/diagnostics.
/// Callers performing private persistence should use [`private_app_data_dir`] so persistence
/// disables cleanly when no private user directory is available.
pub fn default_app_data_dir() -> PathBuf {
    private_app_data_dir()
        .unwrap_or_else(|| std::env::temp_dir().join(format!("sciget-app-v2-{}", Uuid::new_v4())))
}

/// Returns the private per-user logs directory, or `None` when private user storage is unavailable.
pub fn private_logs_dir() -> Option<PathBuf> {
    private_app_data_dir().map(|d| d.join("logs"))
}

/// Result of initializing private per-user rotating application disk logging.
///
/// Guarantees `log_dir` is `Some` if and only if disk persistence is active (`writer.is_some()`),
/// and `disabled_reason` explains why disk logging is inactive when `writer` is `None`. Never
/// exposes a nonexistent or shared temporary fallback path to the UI or diagnostics.
#[derive(Debug, Clone)]
pub struct AppLoggingInit {
    pub writer: Option<RotatingLogWriter>,
    pub log_dir: Option<PathBuf>,
    pub disabled_reason: Option<String>,
}

/// Initializes private per-user rotating application disk logging using [`private_logs_dir`].
pub fn init_app_logging() -> AppLoggingInit {
    init_app_logging_in(private_logs_dir())
}

/// Initializes rotating application disk logging inside `logs_dir`, returning `log_dir: None` and
/// a clear `disabled_reason` whenever private storage is unavailable or fails directory/file
/// permission or symlink checks.
pub fn init_app_logging_in(logs_dir: Option<PathBuf>) -> AppLoggingInit {
    let Some(dir) = logs_dir else {
        return AppLoggingInit {
            writer: None,
            log_dir: None,
            disabled_reason: Some(
                "Private user data directory unavailable (in-memory only).".into(),
            ),
        };
    };
    match RotatingLogWriter::open(dir) {
        Ok(writer) => {
            let active_dir = writer.logs_dir().to_path_buf();
            AppLoggingInit {
                writer: Some(writer),
                log_dir: Some(active_dir),
                disabled_reason: None,
            }
        }
        Err(err) => AppLoggingInit {
            writer: None,
            log_dir: None,
            disabled_reason: Some(redact_secrets(&err.to_string())),
        },
    }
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
    // ASCII lowercasing keeps byte offsets, so a single copy serves the whole scan.
    let lower = input.to_ascii_lowercase();
    let find_token = |from: usize| lower[from..].find("token=").map(|i| from + i);
    let mut out = String::with_capacity(input.len());
    let mut pos = 0;
    let mut next_token = find_token(0);
    let mut next_bearer = find_bearer_prefix(&lower, 0);
    loop {
        // Search again only for matches the scan has moved past, so no text is searched twice.
        if next_token.is_some_and(|start| start < pos) {
            next_token = find_token(pos);
        }
        if next_bearer.is_some_and(|(start, _)| start < pos) {
            next_bearer = find_bearer_prefix(&lower, pos);
        }
        let (start, value_start, replacement, in_query) = match (next_token, next_bearer) {
            (token, Some((start, value_start))) if token.is_none_or(|t| start < t) => {
                (start, value_start, "Bearer [REDACTED]", false)
            }
            (Some(start), _) => (start, start + "token=".len(), "token=[REDACTED]", true),
            (None, _) => {
                out.push_str(&input[pos..]);
                return out;
            }
        };
        out.push_str(&input[pos..start]);
        out.push_str(replacement);
        let value = &input[value_start..];
        let value_len = value
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '"' | '\'' | ',' | ';' | '}')
                    || (in_query && matches!(c, '&' | '#'))
            })
            .unwrap_or(value.len());
        pos = value_start + value_len;
    }
}

/// Finds `bearer` followed by one or more ASCII whitespace characters (spaces or tabs) at or after
/// `offset` and returns `(start_of_bearer, index_after_whitespace)`.
fn find_bearer_prefix(lower: &str, mut offset: usize) -> Option<(usize, usize)> {
    let bytes = lower.as_bytes();
    while let Some(rel) = lower[offset..].find("bearer") {
        let idx = offset + rel;
        let after_word = idx + 6;
        if after_word < bytes.len() && matches!(bytes[after_word], b' ' | b'\t') {
            let mut ws_end = after_word;
            while ws_end < bytes.len() && matches!(bytes[ws_end], b' ' | b'\t') {
                ws_end += 1;
            }
            return Some((idx, ws_end));
        }
        offset = after_word;
    }
    None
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
    // End of the string most recently scanned. Quotes before it are escaped and share that end.
    let mut string_end = Some(0);

    while i < bytes.len() {
        if bytes[i] == b'"' {
            if string_end.is_some_and(|end| end <= i) {
                string_end = find_json_string_end(bytes, i + 1);
            }
            if let Some(key_end) = string_end
                && is_secret_json_key(&bytes[i + 1..key_end])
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
                    if j < bytes.len() && bytes[j] == b'"' {
                        out.push_str(&input[i..=j]);
                        if let Some(val_end) = find_json_string_end(bytes, j + 1) {
                            out.push_str("[REDACTED]\"");
                            i = val_end + 1;
                        } else {
                            // Truncated JSON secret without a closing quote: conservatively
                            // scrub through end-of-line so partial credentials never reach disk.
                            out.push_str("[REDACTED]");
                            i = bytes.len();
                        }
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

/// Matches a secret key name, either exactly or as a `_`-separated suffix.
fn is_secret_json_key(key: &[u8]) -> bool {
    SECRET_JSON_KEYS.iter().any(|name| {
        key.len().checked_sub(name.len()).is_some_and(|prefix| {
            key[prefix..].eq_ignore_ascii_case(name.as_bytes())
                && (prefix == 0 || key[prefix - 1] == b'_')
        })
    })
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

enum LogMsg {
    Line(String),
    Snapshot {
        app_title: String,
        error_summary: String,
        app_logs: Vec<String>,
        stderr_tail: Vec<String>,
        ndappx_log_path: Option<PathBuf>,
        on_written: Option<Box<dyn FnOnce(PathBuf) + Send>>,
    },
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
        // Open `sciget.log` eagerly before spawning the worker so symlink, directory, or
        // permission failures on the active log file fail closed immediately instead of
        // reporting disk logging as active while silently dropping writes.
        let initial_file = open_private_append(&file_path)?;
        let initial_size = initial_file.metadata().map(|m| m.len()).unwrap_or(0);
        let (tx, rx) = mpsc::sync_channel::<LogMsg>(LOG_CHANNEL_CAPACITY);
        let worker_path = file_path.clone();
        let worker_logs_dir = logs_dir.clone();
        let handle = thread::Builder::new()
            .name("sciget-disk-log".into())
            .spawn(move || {
                let mut sink = DiskRotatingSink::new(
                    worker_path,
                    max_bytes,
                    max_files,
                    initial_file,
                    initial_size,
                );
                while let Ok(msg) = rx.recv() {
                    match msg {
                        LogMsg::Line(line) => sink.append_line(&line),
                        LogMsg::Snapshot {
                            app_title,
                            error_summary,
                            app_logs,
                            stderr_tail,
                            ndappx_log_path,
                            on_written,
                        } => {
                            if let Ok(path) = write_failure_snapshot(
                                &worker_logs_dir,
                                &app_title,
                                &error_summary,
                                &app_logs,
                                &stderr_tail,
                                ndappx_log_path.as_deref(),
                            ) && let Some(cb) = on_written
                            {
                                cb(path);
                            }
                        }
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

    /// Enqueues a bounded, off-UI redacted failure snapshot on the background log worker.
    /// Drops gracefully if the bounded channel is full so the UI thread never blocks on disk I/O.
    pub fn write_failure_snapshot_async(
        &self,
        app_title: String,
        error_summary: String,
        app_logs: Vec<String>,
        stderr_tail: Vec<String>,
        ndappx_log_path: Option<PathBuf>,
        on_written: Option<Box<dyn FnOnce(PathBuf) + Send>>,
    ) {
        let _ = self.tx.try_send(LogMsg::Snapshot {
            app_title,
            error_summary,
            app_logs,
            stderr_tail,
            ndappx_log_path,
            on_written,
        });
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
    fn new(
        file_path: PathBuf,
        max_bytes: u64,
        max_files: usize,
        initial_file: File,
        initial_size: u64,
    ) -> Self {
        let sink = Self {
            file_path,
            max_bytes,
            max_files,
            current_size: initial_size,
            file: Some(initial_file),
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
        content.push_str(&format!(
            "NeurodeskAppX log: {}\n",
            redact_secrets(&nd_path.display().to_string())
        ));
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
    if let Ok(meta) = fs::symlink_metadata(dir)
        && (meta.file_type().is_symlink() || !meta.is_dir())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to use non-directory or symlink path {}", dir.display()),
        ));
    }
    fs::create_dir_all(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to use non-directory or symlink path {}", dir.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn reject_existing_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing to open symlink or non-regular log path {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn open_private_append(path: &Path) -> io::Result<File> {
    reject_existing_symlink(path)?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

fn open_private_create(path: &Path) -> io::Result<File> {
    reject_existing_symlink(path)?;
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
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
    fn redaction_handles_overlapping_and_non_ascii_input() {
        assert_eq!(
            redact_secrets("é BEARER abc ü Token=x&a=1 bearer token=y, İ token=z"),
            "é Bearer [REDACTED] ü token=[REDACTED]&a=1 Bearer [REDACTED], İ token=[REDACTED]"
        );
        assert_eq!(
            redact_secrets(r#"{"msg":"say \"hi\"","Auth_Secret":"s","tokens":"n"}"#),
            r#"{"msg":"say \"hi\"","Auth_Secret":"[REDACTED]","tokens":"n"}"#
        );
    }

    #[test]
    fn redaction_time_grows_linearly_with_input() {
        // Each input would need billions of steps if every match rescanned the remainder.
        let repeats = 100_000;
        let started = std::time::Instant::now();
        let tokens = redact_secrets(&"token=a ".repeat(repeats));
        assert_eq!(tokens.matches("token=[REDACTED]").count(), repeats);
        let bearers = redact_secrets(&"bearer a ".repeat(repeats));
        assert_eq!(bearers.matches("Bearer [REDACTED]").count(), repeats);
        let escaped_quotes = format!("\"{}", "\\\"".repeat(repeats));
        assert_eq!(redact_secrets(&escaped_quotes), escaped_quotes);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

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

        // Multi-space / tab Bearer credentials and truncated JSON secret fields must also redact.
        let tricky = "Authorization: Bearer   multi-space-cred\tBearer\ttab-cred {\"token\":\"truncated-secret-without-closing-quote";
        let clean_tricky = redact_secrets(tricky);
        assert!(
            !clean_tricky.contains("multi-space-cred"),
            "multi-space bearer leaked: {clean_tricky}"
        );
        assert!(
            !clean_tricky.contains("tab-cred"),
            "tab bearer leaked: {clean_tricky}"
        );
        assert!(
            !clean_tricky.contains("truncated-secret-without-closing-quote"),
            "truncated JSON secret leaked: {clean_tricky}"
        );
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
                Some(Path::new("/tmp/ndappx-1.log?token=pathsecret")),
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
        assert!(!latest.contains("pathsecret"));
        assert!(latest.contains("/tmp/ndappx-1.log?token=[REDACTED]"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn init_app_logging_in_reports_enabled_and_disabled_states_without_fallback_path() {
        // 1. Missing private user data directory disables disk logging with no fallback path.
        let missing = init_app_logging_in(None);
        assert!(missing.writer.is_none());
        assert!(missing.log_dir.is_none());
        let reason = missing
            .disabled_reason
            .as_deref()
            .expect("disabled reason for missing private dir");
        assert!(reason.contains("unavailable"), "unexpected reason: {reason}");

        // 2. Non-directory target fails private directory checks and records log_dir = None.
        let tmp = std::env::temp_dir().join(format!("sciget-log-init-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&tmp).unwrap();
        let blocking_file = tmp.join("not-a-dir");
        fs::write(&blocking_file, b"file").unwrap();
        let file_err = init_app_logging_in(Some(blocking_file.clone()));
        assert!(file_err.writer.is_none());
        assert!(file_err.log_dir.is_none());
        let file_reason = file_err
            .disabled_reason
            .as_deref()
            .expect("disabled reason for non-directory path");
        assert!(
            file_reason.contains("refusing to use non-directory or symlink"),
            "unexpected reason: {file_reason}"
        );

        // 3. Symlink target is refused on Unix without traversing or exposing a fallback path.
        #[cfg(unix)]
        {
            let real_target = tmp.join("real-target");
            fs::create_dir_all(&real_target).unwrap();
            let symlink_dir = tmp.join("symlink-logs");
            std::os::unix::fs::symlink(&real_target, &symlink_dir).unwrap();
            let sym_err = init_app_logging_in(Some(symlink_dir));
            assert!(sym_err.writer.is_none());
            assert!(sym_err.log_dir.is_none());
            let sym_reason = sym_err
                .disabled_reason
                .as_deref()
                .expect("disabled reason for symlink dir");
            assert!(
                sym_reason.contains("symlink"),
                "expected symlink reason, got: {sym_reason}"
            );
        }

        // 4. Unopenable `sciget.log` (directory or symlink) must fail closed during init.
        let dir_log_parent = tmp.join("log-is-dir");
        fs::create_dir_all(dir_log_parent.join("sciget.log")).unwrap();
        let dir_log_err = init_app_logging_in(Some(dir_log_parent));
        assert!(dir_log_err.writer.is_none());
        assert!(dir_log_err.log_dir.is_none());
        let dir_log_reason = dir_log_err
            .disabled_reason
            .as_deref()
            .expect("disabled reason when sciget.log is a directory");
        assert!(
            dir_log_reason.contains("non-regular log path"),
            "unexpected reason: {dir_log_reason}"
        );

        #[cfg(unix)]
        {
            let sym_log_parent = tmp.join("log-is-symlink");
            fs::create_dir_all(&sym_log_parent).unwrap();
            let decoy = tmp.join("decoy.log");
            fs::write(&decoy, b"decoy").unwrap();
            std::os::unix::fs::symlink(&decoy, sym_log_parent.join("sciget.log")).unwrap();
            let sym_log_err = init_app_logging_in(Some(sym_log_parent));
            assert!(sym_log_err.writer.is_none());
            assert!(sym_log_err.log_dir.is_none());
            let sym_log_reason = sym_log_err
                .disabled_reason
                .as_deref()
                .expect("disabled reason when sciget.log is a symlink");
            assert!(
                sym_log_reason.contains("symlink"),
                "unexpected reason: {sym_log_reason}"
            );
        }

        // 5. Valid private directory enables rotating disk logging and records exact log_dir.
        let valid_dir = tmp.join("logs");
        let enabled = init_app_logging_in(Some(valid_dir.clone()));
        assert!(enabled.writer.is_some());
        assert_eq!(enabled.log_dir.as_deref(), Some(valid_dir.as_path()));
        assert!(enabled.disabled_reason.is_none());
        enabled.writer.unwrap().shutdown();

        let _ = fs::remove_dir_all(&tmp);
    }
}
